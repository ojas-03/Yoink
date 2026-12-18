//! Conversions between the canonical layout model (`yoink-layout`) and
//! the bounded wire mirror types (`yoink-proto`), plus the two crates'
//! `DeviceId` types (spec 3.5). The wire types travel in
//! `ControlMessage::DisplayReport` and `ControlMessage::LayoutSync`.
//!
//! Decoding already bounds every wire field before it is used (I8); the
//! `*_from_wire` conversions re-check those bounds so a `WireLayout` or
//! `WireMonitor` built by hand rather than decoded is still safe. What
//! the wire cannot know — the model rules in `yoink_layout::validate` —
//! is left to the caller, which holds the `DisplayMap` the rules need.

use yoink_layout::{
    DiagramPoint, Direction, EdgeRef, Layout, Link, LinkId, Monitor, MonitorId, PxRect, Side, Span,
};
use yoink_proto::{
    CodecError, WireEdgeRef, WireLayout, WireLink, WireLinkDirection, WireMonitor, WirePosition,
    WireSide, WireSpan, check_layout, check_monitors,
};

/// Why a wire value could not be converted into a layout value.
/// The payload carries the fixed reason only, never peer bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LayoutWireError {
    /// A wire monitor breaks the monitor bounds.
    #[error("invalid monitor: {0}")]
    InvalidMonitor(&'static str),
    /// A wire link, position or the layout itself breaks the wire bounds.
    #[error("invalid link or layout: {0}")]
    InvalidLink(&'static str),
}

/// The fixed reason inside a [`CodecError`], or a generic one.
fn reason(error: &CodecError) -> &'static str {
    match error {
        CodecError::Invalid(reason) => reason,
        _ => "invalid layout value",
    }
}

/// Converts a monitor into its wire form.
pub fn monitor_to_wire(monitor: &Monitor) -> WireMonitor {
    WireMonitor {
        id: monitor.id.0.clone(),
        left: monitor.rect.left,
        top: monitor.rect.top,
        right: monitor.rect.right,
        bottom: monitor.rect.bottom,
        scale_percent: monitor.scale_percent,
        primary: monitor.primary,
    }
}

/// Converts a wire monitor into the model form, re-checking the wire
/// bounds (id non-empty and capped, rect non-empty, scale in range).
///
/// # Errors
///
/// [`LayoutWireError::InvalidMonitor`] when the monitor breaks a bound.
pub fn monitor_from_wire(wire: &WireMonitor) -> Result<Monitor, LayoutWireError> {
    check_monitors(std::slice::from_ref(wire))
        .map_err(|e| LayoutWireError::InvalidMonitor(reason(&e)))?;
    Ok(Monitor {
        id: MonitorId(wire.id.clone()),
        rect: PxRect {
            left: wire.left,
            top: wire.top,
            right: wire.right,
            bottom: wire.bottom,
        },
        scale_percent: wire.scale_percent,
        primary: wire.primary,
    })
}

/// Converts a layout into its wire form. Positions leave the `BTreeMap`
/// in `DeviceId` order, so the wire form is deterministic.
pub fn layout_to_wire(layout: &Layout) -> WireLayout {
    WireLayout {
        revision: layout.revision,
        links: layout.links.iter().map(link_to_wire).collect(),
        positions: layout
            .positions
            .iter()
            .map(|(device, point)| WirePosition {
                device: proto_device(*device),
                x: point.x,
                y: point.y,
            })
            .collect(),
    }
}

/// Converts a wire layout into the model form, re-checking the wire
/// bounds via [`check_layout`] first.
///
/// # Errors
///
/// [`LayoutWireError::InvalidLink`] when the layout breaks a bound.
pub fn layout_from_wire(wire: &WireLayout) -> Result<Layout, LayoutWireError> {
    check_layout(wire).map_err(|e| LayoutWireError::InvalidLink(reason(&e)))?;
    Ok(Layout {
        revision: wire.revision,
        links: wire.links.iter().map(link_from_wire).collect(),
        positions: wire
            .positions
            .iter()
            .map(|p| (layout_device(p.device), DiagramPoint { x: p.x, y: p.y }))
            .collect(),
    })
}

/// Converts a `yoink_proto` device id into the `yoink_layout` one. Both
/// are the same 32-byte id; the crates stay free of each other, so each
/// defines its own copy.
pub const fn layout_device(id: yoink_proto::DeviceId) -> yoink_layout::DeviceId {
    yoink_layout::DeviceId(id.0)
}

/// Converts a `yoink_layout` device id into the `yoink_proto` one.
pub const fn proto_device(id: yoink_layout::DeviceId) -> yoink_proto::DeviceId {
    yoink_proto::DeviceId(id.0)
}

/// Converts a link into its wire form.
fn link_to_wire(link: &Link) -> WireLink {
    WireLink {
        id: link.id.0,
        a: edge_ref_to_wire(&link.a),
        b: edge_ref_to_wire(&link.b),
        direction: match link.direction {
            Direction::Both => WireLinkDirection::Both,
            Direction::AToB => WireLinkDirection::AToB,
        },
    }
}

/// Converts a wire link into the model form. Only called after
/// [`check_layout`] passed, so every field is in bounds.
fn link_from_wire(link: &WireLink) -> Link {
    Link {
        id: LinkId(link.id),
        a: edge_ref_from_wire(&link.a),
        b: edge_ref_from_wire(&link.b),
        direction: match link.direction {
            WireLinkDirection::Both => Direction::Both,
            WireLinkDirection::AToB => Direction::AToB,
        },
    }
}

/// Converts a link end into its wire form.
fn edge_ref_to_wire(edge: &EdgeRef) -> WireEdgeRef {
    WireEdgeRef {
        device: proto_device(edge.device),
        monitor: edge.monitor.0.clone(),
        side: match edge.side {
            Side::Left => WireSide::Left,
            Side::Right => WireSide::Right,
            Side::Top => WireSide::Top,
            Side::Bottom => WireSide::Bottom,
        },
        span: WireSpan {
            start: edge.span.start,
            end: edge.span.end,
        },
    }
}

/// Converts a wire link end into the model form.
fn edge_ref_from_wire(edge: &WireEdgeRef) -> EdgeRef {
    EdgeRef {
        device: layout_device(edge.device),
        monitor: MonitorId(edge.monitor.clone()),
        side: match edge.side {
            WireSide::Left => Side::Left,
            WireSide::Right => Side::Right,
            WireSide::Top => Side::Top,
            WireSide::Bottom => Side::Bottom,
        },
        span: Span {
            start: edge.span.start,
            end: edge.span.end,
        },
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use proptest::collection::vec;
    use proptest::prelude::*;
    use yoink_layout::DeviceId;
    use yoink_proto::{
        MAX_LINKS, MAX_MONITOR_ID_CHARS, MAX_MONITORS_PER_DEVICE, MAX_ROOM_DEVICES,
        MAX_SCALE_PERCENT, MIN_SCALE_PERCENT,
    };

    /// A device id filled with one byte value.
    fn device(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    /// A monitor id: non-empty and far under the cap.
    fn monitor_id() -> impl Strategy<Value = String> {
        vec(any::<char>(), 1..=32).prop_map(|cs| cs.into_iter().collect())
    }

    /// A monitor that satisfies the wire bounds.
    fn arb_monitor() -> impl Strategy<Value = Monitor> {
        (
            monitor_id(),
            -30_000..=30_000i32,
            -30_000..=30_000i32,
            1..=10_000i32,
            1..=10_000i32,
            MIN_SCALE_PERCENT..=MAX_SCALE_PERCENT,
            any::<bool>(),
        )
            .prop_map(
                |(id, left, top, width, height, scale_percent, primary)| Monitor {
                    id: MonitorId(id),
                    rect: PxRect {
                        left,
                        top,
                        right: left + width,
                        bottom: top + height,
                    },
                    scale_percent,
                    primary,
                },
            )
    }

    fn arb_side() -> impl Strategy<Value = Side> {
        prop_oneof![
            Just(Side::Left),
            Just(Side::Right),
            Just(Side::Top),
            Just(Side::Bottom)
        ]
    }

    /// A span with `start < end`.
    fn arb_span() -> impl Strategy<Value = Span> {
        (0..u16::MAX)
            .prop_flat_map(|start| (Just(start), start + 1..=u16::MAX))
            .prop_map(|(start, end)| Span { start, end })
    }

    fn arb_edge_ref() -> impl Strategy<Value = EdgeRef> {
        (any::<[u8; 32]>(), monitor_id(), arb_side(), arb_span()).prop_map(
            |(device, monitor, side, span)| EdgeRef {
                device: DeviceId(device),
                monitor: MonitorId(monitor),
                side,
                span,
            },
        )
    }

    fn arb_link() -> impl Strategy<Value = Link> {
        (
            any::<u64>(),
            arb_edge_ref(),
            arb_edge_ref(),
            prop_oneof![Just(Direction::Both), Just(Direction::AToB)],
        )
            .prop_map(|(id, a, b, direction)| Link {
                id: LinkId(id),
                a,
                b,
                direction,
            })
    }

    /// A finite coordinate.
    fn finite() -> impl Strategy<Value = f32> {
        any::<f32>().prop_map(|f| if f.is_finite() { f } else { 0.0 })
    }

    /// A wire-valid layout: at most [`MAX_LINKS`] links and
    /// [`MAX_ROOM_DEVICES`] positions, `BTreeMap` keys already distinct.
    fn arb_layout() -> impl Strategy<Value = Layout> {
        use std::collections::BTreeMap;
        (
            any::<u64>(),
            vec(arb_link(), 0..=MAX_LINKS),
            vec(
                (any::<[u8; 32]>(), finite(), finite()),
                0..=MAX_ROOM_DEVICES,
            ),
        )
            .prop_map(|(revision, links, position_rows)| {
                let positions: BTreeMap<DeviceId, DiagramPoint> = position_rows
                    .into_iter()
                    .map(|(device, x, y)| (DeviceId(device), DiagramPoint { x, y }))
                    .collect();
                Layout {
                    revision,
                    links,
                    positions,
                }
            })
    }

    /// One valid monitor.
    fn monitor() -> WireMonitor {
        WireMonitor {
            id: "\\\\.\\DISPLAY1".to_string(),
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
            scale_percent: 100,
            primary: true,
        }
    }

    /// One valid wire link between two different devices.
    fn wire_link() -> WireLink {
        WireLink {
            id: 1,
            a: WireEdgeRef {
                device: yoink_proto::DeviceId([1; 32]),
                monitor: "m1".to_string(),
                side: WireSide::Right,
                span: WireSpan {
                    start: 0,
                    end: u16::MAX,
                },
            },
            b: WireEdgeRef {
                device: yoink_proto::DeviceId([2; 32]),
                monitor: "m1".to_string(),
                side: WireSide::Left,
                span: WireSpan {
                    start: 0,
                    end: u16::MAX,
                },
            },
            direction: WireLinkDirection::Both,
        }
    }

    proptest! {
        /// A model layout survives the wire form and back unchanged, as
        /// does every monitor. Positions keep their `DeviceId` order on
        /// the wire so the round trip is exact.
        #[test]
        fn layout_wire_roundtrip_proptest(
            layout in arb_layout(),
            monitors in vec(arb_monitor(), 0..=MAX_MONITORS_PER_DEVICE),
        ) {
            let wire = layout_to_wire(&layout);
            // The wire form is always within bounds when it started from
            // a well-formed model value.
            prop_assert_eq!(check_layout(&wire), Ok(()));
            prop_assert_eq!(layout_from_wire(&wire).unwrap(), layout);
            for monitor in &monitors {
                let wire = monitor_to_wire(monitor);
                prop_assert_eq!(monitor_from_wire(&wire).unwrap(), monitor.clone());
            }
        }
    }

    #[test]
    fn wire_rejects_semantically_invalid_monitor() {
        // The valid baseline converts.
        let ok = monitor();
        let converted = monitor_from_wire(&ok).unwrap();
        assert_eq!(converted.id, MonitorId(ok.id.clone()));
        assert_eq!(converted.scale_percent, ok.scale_percent);

        // Empty and over-long monitor ids.
        let mut bad = monitor();
        bad.id = String::new();
        assert!(matches!(
            monitor_from_wire(&bad),
            Err(LayoutWireError::InvalidMonitor("empty monitor id"))
        ));
        let mut bad = monitor();
        bad.id = "é".repeat(MAX_MONITOR_ID_CHARS + 1);
        assert!(matches!(
            monitor_from_wire(&bad),
            Err(LayoutWireError::InvalidMonitor("monitor id too long"))
        ));

        // Degenerate and inverted rects.
        let mut bad = monitor();
        bad.right = bad.left;
        assert!(matches!(
            monitor_from_wire(&bad),
            Err(LayoutWireError::InvalidMonitor("invalid monitor rect"))
        ));
        let mut bad = monitor();
        bad.bottom = bad.top;
        assert!(matches!(
            monitor_from_wire(&bad),
            Err(LayoutWireError::InvalidMonitor("invalid monitor rect"))
        ));
        // Negative coordinates are fine.
        let ok = WireMonitor {
            left: -1920,
            top: -10,
            right: 0,
            bottom: 1070,
            ..monitor()
        };
        assert!(monitor_from_wire(&ok).is_ok());

        // Scale percent outside the accepted range.
        for scale in [0, MIN_SCALE_PERCENT - 1, MAX_SCALE_PERCENT + 1] {
            let mut bad = monitor();
            bad.scale_percent = scale;
            assert_eq!(
                monitor_from_wire(&bad),
                Err(LayoutWireError::InvalidMonitor(
                    "monitor scale out of range"
                )),
                "scale {scale}"
            );
        }

        // A layout whose link breaks a wire bound: span start >= end.
        let mut bad_link = wire_link();
        bad_link.a.span = WireSpan { start: 10, end: 10 };
        let bad_layout = WireLayout {
            revision: 3,
            links: vec![bad_link],
            positions: Vec::new(),
        };
        assert!(matches!(
            layout_from_wire(&bad_layout),
            Err(LayoutWireError::InvalidLink("invalid span"))
        ));

        // Over the link count limit.
        let too_many: Vec<WireLink> = (0..=MAX_LINKS)
            .map(|i| WireLink {
                id: i as u64,
                ..wire_link()
            })
            .collect();
        let bad_layout = WireLayout {
            revision: 1,
            links: too_many,
            positions: Vec::new(),
        };
        assert!(matches!(
            layout_from_wire(&bad_layout),
            Err(LayoutWireError::InvalidLink("too many links"))
        ));

        // Two positions naming the same device.
        let bad_layout = WireLayout {
            revision: 1,
            links: Vec::new(),
            positions: vec![
                WirePosition {
                    device: yoink_proto::DeviceId([7; 32]),
                    x: 0.0,
                    y: 0.0,
                },
                WirePosition {
                    device: yoink_proto::DeviceId([7; 32]),
                    x: 5.0,
                    y: 9.0,
                },
            ],
        };
        assert!(matches!(
            layout_from_wire(&bad_layout),
            Err(LayoutWireError::InvalidLink("duplicate position device"))
        ));

        // A non-finite diagram coordinate.
        let bad_layout = WireLayout {
            revision: 1,
            links: Vec::new(),
            positions: vec![WirePosition {
                device: yoink_proto::DeviceId([7; 32]),
                x: f32::NAN,
                y: 0.0,
            }],
        };
        assert!(matches!(
            layout_from_wire(&bad_layout),
            Err(LayoutWireError::InvalidLink("non-finite position"))
        ));
    }

    #[test]
    fn device_id_conversions_preserve_bytes() {
        let layout_id = device(0x5a);
        let proto_id = proto_device(layout_id);
        assert_eq!(proto_id, yoink_proto::DeviceId([0x5a; 32]));
        assert_eq!(layout_device(proto_id), layout_id);
    }
}
