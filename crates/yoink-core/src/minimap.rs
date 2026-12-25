//! Builds the [`RoomMap`] the overlay shows. Pure, like the layout
//! machine.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use yoink_layout::{DeviceId, DisplayMap, Layout, Monitor, PxPoint};
use yoink_platform::{MapRect, MapScreen, MapVisitor, RoomMap, guest_color};

/// A PC that reported no monitors is drawn as one screen of this shape.
const UNKNOWN_ASPECT: f32 = 16.0 / 9.0;

/// The box around all of a device's monitors, in its pixels.
struct Desk {
    left: i64,
    top: i64,
    w: i64,
    h: i64,
}

impl Desk {
    /// `None` without a usable monitor.
    fn of(monitors: &[Monitor]) -> Option<Self> {
        let rects = || monitors.iter().map(|m| m.rect).filter(|r| r.is_valid());
        let left = i64::from(rects().map(|r| r.left).min()?);
        let top = i64::from(rects().map(|r| r.top).min()?);
        Some(Self {
            left,
            top,
            w: i64::from(rects().map(|r| r.right).max()?) - left,
            h: i64::from(rects().map(|r| r.bottom).max()?) - top,
        })
    }

    /// Where a point lies in the box, `0..=1` both ways.
    fn relative(&self, x: i32, y: i32) -> (f32, f32) {
        let part = |v: i32, from: i64, len: i64| {
            ((i64::from(v) - from) as f32 / len as f32).clamp(0.0, 1.0)
        };
        (part(x, self.left, self.w), part(y, self.top, self.h))
    }
}

/// The map for this device, `own`: the PCs whose cursors are here
/// (`visitors`) and, while our cursor is `away` on another PC, the
/// screens of everyone in `members` in the order they stand, with the
/// cursor's place among them. `None` when there is neither.
pub fn room_map(
    layout: &Layout,
    displays: &DisplayMap,
    members: &BTreeSet<DeviceId>,
    own: DeviceId,
    away: Option<(DeviceId, PxPoint)>,
    visitors: &[DeviceId],
) -> Option<RoomMap> {
    if away.is_none() && visitors.is_empty() {
        return None;
    }
    let mut map = RoomMap {
        visitors: visitors
            .iter()
            .map(|device| MapVisitor {
                device: *device,
                color: guest_color(device),
            })
            .collect(),
        screens: Vec::new(),
        cursor: None,
        color: guest_color(&own),
    };
    let Some((at, point)) = away else {
        return Some(map);
    };
    let mut order: Vec<DeviceId> = members.iter().copied().collect();
    let x_of = |device: &DeviceId| layout.positions.get(device).map(|p| p.x);
    order.sort_by(|a, b| match (x_of(a), x_of(b)) {
        (Some(x), Some(y)) => x.total_cmp(&y).then_with(|| a.cmp(b)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.cmp(b),
    });
    for device in order {
        let monitors = displays.get(&device).unwrap_or_default();
        let desk = Desk::of(monitors);
        let whole = MapRect {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        };
        let rects = desk.as_ref().map_or_else(
            || vec![whole],
            |desk| {
                let valid = monitors.iter().filter(|m| m.rect.is_valid());
                valid
                    .map(|m| {
                        let (x, y) = desk.relative(m.rect.left, m.rect.top);
                        let (right, bottom) = desk.relative(m.rect.right, m.rect.bottom);
                        MapRect {
                            x,
                            y,
                            w: right - x,
                            h: bottom - y,
                        }
                    })
                    .collect()
            },
        );
        if device == at {
            map.cursor = desk.as_ref().map(|desk| desk.relative(point.x, point.y));
        }
        map.screens.push(MapScreen {
            device,
            aspect: desk.map_or(UNKNOWN_ASPECT, |desk| desk.w as f32 / desk.h as f32),
            monitors: rects,
            own: device == own,
            has_cursor: device == at,
        });
    }
    Some(map)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use yoink_layout::{DiagramPoint, MonitorId, PxRect};

    use super::*;

    fn device(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    fn monitor(left: i32, top: i32, right: i32, bottom: i32) -> Monitor {
        Monitor {
            id: MonitorId(format!("{left}")),
            rect: PxRect {
                left,
                top,
                right,
                bottom,
            },
            scale_percent: 100,
            primary: left == 0,
        }
    }

    /// Device 2 stands left of device 1 and has an external monitor on
    /// its left; device 3 never reported monitors.
    fn room() -> (Layout, DisplayMap, BTreeSet<DeviceId>) {
        let mut layout = Layout::default();
        for (n, x) in [(1, 120.0), (2, 0.0)] {
            layout
                .positions
                .insert(device(n), DiagramPoint { x, y: 0.0 });
        }
        let mut displays = DisplayMap::new();
        displays.set(device(1), vec![monitor(0, 0, 1600, 1000)]);
        displays.set(
            device(2),
            vec![monitor(0, 0, 1000, 1000), monitor(-1000, 500, 0, 1000)],
        );
        (layout, displays, [1, 2, 3].map(device).into())
    }

    #[test]
    fn at_home_only_visitors_are_shown() {
        let (layout, displays, members) = room();
        let map = |visitors: &[DeviceId]| {
            room_map(&layout, &displays, &members, device(1), None, visitors)
        };
        assert_eq!(map(&[]), None);
        let dots = map(&[device(3), device(2)]).unwrap();
        let who: Vec<_> = dots.visitors.iter().map(|v| (v.device, v.color)).collect();
        assert_eq!(who, [device(3), device(2)].map(|d| (d, guest_color(&d))));
        assert!(dots.screens.is_empty() && dots.cursor.is_none());
    }

    #[test]
    fn away_the_whole_room_and_the_cursors_place_are_shown() {
        let (layout, displays, members) = room();
        let at = |x, y| {
            let away = Some((device(2), PxPoint { x, y }));
            room_map(&layout, &displays, &members, device(1), away, &[device(3)]).unwrap()
        };
        let map = at(-1000, 0);
        let order: Vec<_> = map
            .screens
            .iter()
            .map(|s| (s.device, s.own, s.has_cursor))
            .collect();
        assert_eq!(
            order,
            [
                (device(2), false, true),
                (device(1), true, false),
                (device(3), false, false)
            ]
        );
        assert_eq!(map.screens[0].aspect, 2.0);
        let external = map.screens[0].monitors[1];
        assert_eq!((external.x, external.y), (0.0, 0.5));
        assert_eq!((external.w, external.h), (0.5, 0.5));
        assert_eq!(map.visitors.len(), 1);
        assert_eq!(map.color, guest_color(&device(1)));

        assert_eq!(map.cursor, Some((0.0, 0.0)));
        assert_eq!(at(500, 250).cursor, Some((0.75, 0.25)));
        assert_eq!(at(9_000, i32::MAX).cursor, Some((1.0, 1.0)));
    }
}
