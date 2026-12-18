//! Placement helpers for the layout editor.
//!
//! This task implements [`suggest_position`]. `suggest_links` arrives in
//! a later task (P2-T7a) in this same file.

use std::collections::BTreeMap;

use crate::types::{DeviceId, DiagramPoint};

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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn device(n: u8) -> DeviceId {
        DeviceId([n; 32])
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
}
