//! Bounded wire mirror types for the layout model (spec 3.5): the
//! monitors each device reports and the host's link graph and diagram
//! positions, carried by `ControlMessage::DisplayReport` and
//! `ControlMessage::LayoutSync`. `yoink-layout` holds the canonical
//! model and its semantic rules; the checks here enforce only what a
//! peer can break on the wire (invariant I8), and run from
//! `ControlMessage::check_limits` before the values are used.

use serde::{Deserialize, Serialize};

use crate::{
    CodecError, DeviceId, MAX_LINKS, MAX_MONITOR_ID_CHARS, MAX_MONITORS_PER_DEVICE,
    MAX_ROOM_DEVICES, MAX_SCALE_PERCENT, MIN_SCALE_PERCENT,
};

/// A monitor as described on the wire: an opaque stable id and its
/// physical-pixel rect in the owning device's virtual-desktop space.
/// Coordinates may be negative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireMonitor {
    /// The stable monitor id. Opaque — never shown or sanitised — but
    /// non-empty and at most [`MAX_MONITOR_ID_CHARS`] characters.
    pub id: String,
    /// Left edge in physical pixels.
    pub left: i32,
    /// Top edge in physical pixels.
    pub top: i32,
    /// Right edge in physical pixels. Always greater than `left`.
    pub right: i32,
    /// Bottom edge in physical pixels. Always greater than `top`.
    pub bottom: i32,
    /// DPI scale, [`MIN_SCALE_PERCENT`] to [`MAX_SCALE_PERCENT`]
    /// (100 = 96 DPI).
    pub scale_percent: u16,
    /// Whether this is the device's primary monitor.
    pub primary: bool,
}

/// Which edge of a monitor a link attaches to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireSide {
    /// The left edge.
    Left,
    /// The right edge.
    Right,
    /// The top edge.
    Top,
    /// The bottom edge.
    Bottom,
}

/// A fraction of a monitor edge, measured top to bottom or left to
/// right. Fixed point so layouts are exactly comparable and
/// serialisable (spec 3.5). `start` is always less than `end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireSpan {
    /// Start of the span, 0 to `u16::MAX`.
    pub start: u16,
    /// End of the span, greater than `start`.
    pub end: u16,
}

/// One end of a link: an edge of one monitor of one device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireEdgeRef {
    /// The device that owns the monitor.
    pub device: DeviceId,
    /// The monitor's stable id: non-empty and at most
    /// [`MAX_MONITOR_ID_CHARS`] characters.
    pub monitor: String,
    /// Which edge.
    pub side: WireSide,
    /// Which part of the edge.
    pub span: WireSpan,
}

/// Whether a link carries the cursor in both directions or only one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireLinkDirection {
    /// The cursor may cross in both directions.
    Both,
    /// The cursor may cross only from `a`'s device to `b`'s.
    AToB,
}

/// A link between two monitor edges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireLink {
    /// The link's id, unique within a layout.
    pub id: u64,
    /// One end.
    pub a: WireEdgeRef,
    /// The other end.
    pub b: WireEdgeRef,
    /// Which way the cursor may cross.
    pub direction: WireLinkDirection,
}

/// A device node's position in the layout diagram. Cosmetic only.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WirePosition {
    /// The device.
    pub device: DeviceId,
    /// Horizontal position; finite.
    pub x: f32,
    /// Vertical position; finite.
    pub y: f32,
}

/// The host's full layout: the links plus each device's diagram
/// position.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireLayout {
    /// Increases with every accepted change; older revisions are
    /// ignored.
    pub revision: u64,
    /// The edge links, at most [`MAX_LINKS`].
    pub links: Vec<WireLink>,
    /// The diagram positions, at most [`MAX_ROOM_DEVICES`] and at most
    /// one per device.
    pub positions: Vec<WirePosition>,
}

/// Checks a `DisplayReport`'s monitor list (invariant I8): at most
/// [`MAX_MONITORS_PER_DEVICE`] entries, each one valid.
pub fn check_monitors(monitors: &[WireMonitor]) -> Result<(), CodecError> {
    if monitors.len() > MAX_MONITORS_PER_DEVICE {
        return Err(CodecError::Invalid("too many monitors"));
    }
    monitors.iter().try_for_each(check_monitor)
}

/// Checks a layout's wire bounds (invariant I8): at most [`MAX_LINKS`]
/// links and [`MAX_ROOM_DEVICES`] positions, every span `start < end`,
/// every monitor id non-empty and capped, every position coordinate
/// finite, and no device positioned twice. This is a shape check only:
/// model rules such as "a link joins two different devices" belong to
/// `yoink-layout`, not the wire.
pub fn check_layout(layout: &WireLayout) -> Result<(), CodecError> {
    if layout.links.len() > MAX_LINKS {
        return Err(CodecError::Invalid("too many links"));
    }
    if layout.positions.len() > MAX_ROOM_DEVICES {
        return Err(CodecError::Invalid("too many positions"));
    }
    for link in &layout.links {
        check_edge_ref(&link.a)?;
        check_edge_ref(&link.b)?;
    }
    for (i, position) in layout.positions.iter().enumerate() {
        check_position(position)?;
        if layout.positions[..i]
            .iter()
            .any(|earlier| earlier.device == position.device)
        {
            return Err(CodecError::Invalid("duplicate position device"));
        }
    }
    Ok(())
}

/// Checks one monitor: a non-empty capped id, a non-empty rect and a
/// scale in range.
fn check_monitor(monitor: &WireMonitor) -> Result<(), CodecError> {
    check_monitor_id(&monitor.id)?;
    if monitor.right <= monitor.left || monitor.bottom <= monitor.top {
        return Err(CodecError::Invalid("invalid monitor rect"));
    }
    if !(MIN_SCALE_PERCENT..=MAX_SCALE_PERCENT).contains(&monitor.scale_percent) {
        return Err(CodecError::Invalid("monitor scale out of range"));
    }
    Ok(())
}

/// Rejects monitor ids that are empty or longer than
/// [`MAX_MONITOR_ID_CHARS`] characters.
fn check_monitor_id(id: &str) -> Result<(), CodecError> {
    if id.is_empty() {
        return Err(CodecError::Invalid("empty monitor id"));
    }
    if id.chars().count() > MAX_MONITOR_ID_CHARS {
        return Err(CodecError::Invalid("monitor id too long"));
    }
    Ok(())
}

/// Checks one end of a link: a non-empty capped monitor id and a span
/// with `start < end`.
fn check_edge_ref(edge: &WireEdgeRef) -> Result<(), CodecError> {
    check_monitor_id(&edge.monitor)?;
    if edge.span.start >= edge.span.end {
        return Err(CodecError::Invalid("invalid span"));
    }
    Ok(())
}

/// Checks that both diagram coordinates are finite.
fn check_position(position: &WirePosition) -> Result<(), CodecError> {
    if !position.x.is_finite() || !position.y.is_finite() {
        return Err(CodecError::Invalid("non-finite position"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::collections::BTreeSet;

    use proptest::collection::vec;
    use proptest::prelude::*;

    use super::*;
    use crate::{
        Capabilities, CertFingerprint, ControlMessage, Hello, ProtocolVersion, WireDeviceInfo,
        decode_control_frame, decode_control_payload, encode_control,
    };

    /// A monitor id: non-empty and far under the cap.
    fn monitor_id() -> impl Strategy<Value = String> {
        vec(any::<char>(), 1..=32).prop_map(|cs| cs.into_iter().collect())
    }

    /// A finite coordinate: NaN and infinities map to 0.
    fn finite() -> impl Strategy<Value = f32> {
        any::<f32>().prop_map(|f| if f.is_finite() { f } else { 0.0 })
    }

    /// A monitor that always satisfies the wire bounds.
    pub(crate) fn wire_monitor() -> impl Strategy<Value = WireMonitor> {
        (
            monitor_id(),
            -30_000..=30_000i32,
            -30_000..=30_000i32,
            1..=10_000i32,
            1..=10_000i32,
            MIN_SCALE_PERCENT..=MAX_SCALE_PERCENT,
            any::<bool>(),
        )
            .prop_map(|(id, left, top, width, height, scale_percent, primary)| {
                WireMonitor {
                    id,
                    left,
                    top,
                    right: left + width,
                    bottom: top + height,
                    scale_percent,
                    primary,
                }
            })
    }

    fn side() -> impl Strategy<Value = WireSide> {
        prop_oneof![
            Just(WireSide::Left),
            Just(WireSide::Right),
            Just(WireSide::Top),
            Just(WireSide::Bottom)
        ]
    }

    /// A span with `start < end`.
    fn span() -> impl Strategy<Value = WireSpan> {
        (0..u16::MAX)
            .prop_flat_map(|start| (Just(start), start + 1..=u16::MAX))
            .prop_map(|(start, end)| WireSpan { start, end })
    }

    fn edge_ref() -> impl Strategy<Value = WireEdgeRef> {
        (any::<[u8; 32]>(), monitor_id(), side(), span()).prop_map(
            |(device, monitor, side, span)| WireEdgeRef {
                device: DeviceId(device),
                monitor,
                side,
                span,
            },
        )
    }

    fn link() -> impl Strategy<Value = WireLink> {
        (
            any::<u64>(),
            edge_ref(),
            edge_ref(),
            prop_oneof![Just(WireLinkDirection::Both), Just(WireLinkDirection::AToB)],
        )
            .prop_map(|(id, a, b, direction)| WireLink {
                id,
                a,
                b,
                direction,
            })
    }

    /// Positions for at most [`MAX_ROOM_DEVICES`] distinct devices.
    fn wire_positions() -> impl Strategy<Value = Vec<WirePosition>> {
        (
            vec(any::<[u8; 32]>(), 0..=MAX_ROOM_DEVICES),
            vec((finite(), finite()), 0..=MAX_ROOM_DEVICES),
        )
            .prop_map(|(devices, coords)| {
                let devices: BTreeSet<DeviceId> = devices.into_iter().map(DeviceId).collect();
                devices
                    .into_iter()
                    .zip(coords)
                    .map(|(device, (x, y))| WirePosition { device, x, y })
                    .collect()
            })
    }

    /// A layout that always satisfies the wire bounds.
    pub(crate) fn wire_layout() -> impl Strategy<Value = WireLayout> {
        (any::<u64>(), vec(link(), 0..=MAX_LINKS), wire_positions()).prop_map(
            |(revision, links, positions)| WireLayout {
                revision,
                links,
                positions,
            },
        )
    }

    /// One valid monitor for the limit tests.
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

    fn report(monitors: Vec<WireMonitor>) -> ControlMessage {
        ControlMessage::DisplayReport {
            device: DeviceId([1; 32]),
            generation: 1,
            monitors,
        }
    }

    /// One valid edge ref for the limit tests; `n` fills the device id.
    fn edge(n: u8) -> WireEdgeRef {
        WireEdgeRef {
            device: DeviceId([n; 32]),
            monitor: "m".to_string(),
            side: WireSide::Left,
            span: WireSpan {
                start: 0,
                end: u16::MAX,
            },
        }
    }

    /// One valid link between two different devices.
    fn one_link() -> WireLink {
        WireLink {
            id: 1,
            a: edge(1),
            b: edge(2),
            direction: WireLinkDirection::Both,
        }
    }

    /// One valid position; `n` fills the device id.
    fn position(n: u8) -> WirePosition {
        WirePosition {
            device: DeviceId([n; 32]),
            x: 0.0,
            y: 0.0,
        }
    }

    fn sync(links: Vec<WireLink>, positions: Vec<WirePosition>) -> ControlMessage {
        ControlMessage::LayoutSync {
            revision: 1,
            layout: WireLayout {
                revision: 1,
                links,
                positions,
            },
        }
    }

    /// Asserts `msg` is rejected by the encoder and, when a misbehaving
    /// peer serialises it raw, by both decoders too.
    fn assert_rejected_everywhere(msg: &ControlMessage, err: CodecError) {
        assert_eq!(msg.check_limits(), Err(err.clone()));
        assert_eq!(encode_control(msg), Err(err.clone()));
        let raw = postcard::to_allocvec(msg).unwrap();
        assert_eq!(decode_control_payload(&raw), Err(err.clone()));
        let mut framed = u32::try_from(raw.len()).unwrap().to_be_bytes().to_vec();
        framed.extend_from_slice(&raw);
        assert_eq!(decode_control_frame(&framed).map(|(m, _)| m), Err(err));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// The frame codec round-trips the two new variants. The general
        /// `control_message` strategy in `frame::tests` covers them too.
        #[test]
        fn control_roundtrip_proptest_includes_new_variants(
            device in any::<[u8; 32]>(),
            generation in any::<u64>(),
            monitors in vec(wire_monitor(), 0..=MAX_MONITORS_PER_DEVICE),
            revision in any::<u64>(),
            layout in wire_layout(),
        ) {
            let report = ControlMessage::DisplayReport {
                device: DeviceId(device),
                generation,
                monitors,
            };
            let framed = encode_control(&report).unwrap();
            let (decoded, rest) = decode_control_frame(&framed).unwrap();
            prop_assert!(rest.is_empty());
            prop_assert_eq!(&decoded, &report);

            let sync = ControlMessage::LayoutSync { revision, layout };
            let framed = encode_control(&sync).unwrap();
            let (decoded, rest) = decode_control_frame(&framed).unwrap();
            prop_assert!(rest.is_empty());
            prop_assert_eq!(&decoded, &sync);
        }
    }

    #[test]
    fn each_limit_rejected() {
        // Valid baselines pass.
        assert_eq!(report(vec![monitor()]).check_limits(), Ok(()));
        assert_eq!(report(Vec::new()).check_limits(), Ok(()));
        assert_eq!(
            sync(vec![one_link()], vec![position(1)]).check_limits(),
            Ok(())
        );
        assert_eq!(sync(Vec::new(), Vec::new()).check_limits(), Ok(()));

        // More than MAX_MONITORS_PER_DEVICE monitors.
        let too_many = vec![monitor(); MAX_MONITORS_PER_DEVICE + 1];
        assert_rejected_everywhere(&report(too_many), CodecError::Invalid("too many monitors"));

        // Monitor id empty, and one character over the cap.
        let mut bad = monitor();
        bad.id = String::new();
        assert_rejected_everywhere(&report(vec![bad]), CodecError::Invalid("empty monitor id"));
        let mut bad = monitor();
        bad.id = "m".repeat(MAX_MONITOR_ID_CHARS + 1);
        assert_rejected_everywhere(
            &report(vec![bad]),
            CodecError::Invalid("monitor id too long"),
        );
        // At the cap is fine, and characters are counted, not bytes.
        let mut ok = monitor();
        ok.id = "é".repeat(MAX_MONITOR_ID_CHARS);
        assert_eq!(report(vec![ok]).check_limits(), Ok(()));
        let mut bad = monitor();
        bad.id = "é".repeat(MAX_MONITOR_ID_CHARS + 1);
        assert_rejected_everywhere(
            &report(vec![bad]),
            CodecError::Invalid("monitor id too long"),
        );

        // Degenerate and inverted rects.
        let mut bad = monitor();
        bad.right = bad.left;
        assert_rejected_everywhere(
            &report(vec![bad]),
            CodecError::Invalid("invalid monitor rect"),
        );
        let mut bad = monitor();
        bad.bottom = bad.top - 1;
        assert_rejected_everywhere(
            &report(vec![bad]),
            CodecError::Invalid("invalid monitor rect"),
        );
        // Negative coordinates are fine.
        let ok = WireMonitor {
            left: -1920,
            top: -10,
            right: 0,
            bottom: 1070,
            ..monitor()
        };
        assert_eq!(report(vec![ok]).check_limits(), Ok(()));

        // Scale percent out of range.
        for scale in [0, MIN_SCALE_PERCENT - 1, MAX_SCALE_PERCENT + 1] {
            let mut bad = monitor();
            bad.scale_percent = scale;
            assert_rejected_everywhere(
                &report(vec![bad]),
                CodecError::Invalid("monitor scale out of range"),
            );
        }
        for scale in [MIN_SCALE_PERCENT, MAX_SCALE_PERCENT] {
            let mut ok = monitor();
            ok.scale_percent = scale;
            assert_eq!(report(vec![ok]).check_limits(), Ok(()));
        }

        // Span start >= end, on either end of the link.
        for (start, end) in [(10u16, 10u16), (u16::MAX, 0)] {
            let mut bad = one_link();
            bad.a.span = WireSpan { start, end };
            assert_rejected_everywhere(
                &sync(vec![bad], Vec::new()),
                CodecError::Invalid("invalid span"),
            );
            let mut bad = one_link();
            bad.b.span = WireSpan { start, end };
            assert_rejected_everywhere(
                &sync(vec![bad], Vec::new()),
                CodecError::Invalid("invalid span"),
            );
        }

        // Monitor ids on links are checked too.
        let mut bad = one_link();
        bad.a.monitor = String::new();
        assert_rejected_everywhere(
            &sync(vec![bad], Vec::new()),
            CodecError::Invalid("empty monitor id"),
        );
        let mut bad = one_link();
        bad.b.monitor = "m".repeat(MAX_MONITOR_ID_CHARS + 1);
        assert_rejected_everywhere(
            &sync(vec![bad], Vec::new()),
            CodecError::Invalid("monitor id too long"),
        );

        // More than MAX_LINKS links.
        let links: Vec<WireLink> = (0..=MAX_LINKS)
            .map(|i| WireLink {
                id: i as u64,
                ..one_link()
            })
            .collect();
        assert_rejected_everywhere(
            &sync(links, Vec::new()),
            CodecError::Invalid("too many links"),
        );

        // More than MAX_ROOM_DEVICES positions.
        let positions: Vec<WirePosition> =
            (0..=MAX_ROOM_DEVICES).map(|i| position(i as u8)).collect();
        assert_rejected_everywhere(
            &sync(Vec::new(), positions),
            CodecError::Invalid("too many positions"),
        );

        // Two positions naming the same device.
        let dupes = vec![
            WirePosition {
                device: DeviceId([7; 32]),
                x: 0.0,
                y: 0.0,
            },
            WirePosition {
                device: DeviceId([7; 32]),
                x: 5.0,
                y: 9.0,
            },
        ];
        assert_rejected_everywhere(
            &sync(Vec::new(), dupes),
            CodecError::Invalid("duplicate position device"),
        );
        // Distinct devices at the limit are fine.
        let ok: Vec<WirePosition> = (0..MAX_ROOM_DEVICES).map(|i| position(i as u8)).collect();
        assert_eq!(sync(Vec::new(), ok).check_limits(), Ok(()));

        // A link joining a device to itself is a model rule, not a wire
        // bound: check_limits accepts it (spec 3.5, phase 2 plan 1.3).
        let self_link = WireLink {
            id: 9,
            a: edge(9),
            b: edge(9),
            direction: WireLinkDirection::Both,
        };
        assert_eq!(sync(vec![self_link], Vec::new()).check_limits(), Ok(()));
    }

    #[test]
    fn finite_check_rejects_nan_and_infinite_positions() {
        for value in [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MAX,
            f32::MIN,
        ] {
            for position in [
                WirePosition {
                    device: DeviceId([3; 32]),
                    x: value,
                    y: 0.0,
                },
                WirePosition {
                    device: DeviceId([3; 32]),
                    x: 0.0,
                    y: value,
                },
            ] {
                let msg = sync(Vec::new(), vec![position]);
                if value.is_finite() {
                    // The largest finite values are still valid wire data.
                    assert_eq!(msg.check_limits(), Ok(()), "x/y = {value}");
                } else {
                    assert_rejected_everywhere(&msg, CodecError::Invalid("non-finite position"));
                }
            }
        }
    }

    #[test]
    fn capability_layout_advertised_and_intersected() {
        let layout = Capabilities::LAYOUT;
        // A real, distinct, non-empty flag.
        assert_ne!(layout, Capabilities::default());
        assert!(layout.contains(Capabilities::LAYOUT));
        assert_eq!(
            Capabilities(0b110).intersection(Capabilities::LAYOUT),
            Capabilities::default()
        );
        assert_eq!(
            Capabilities(0b111).intersection(Capabilities::LAYOUT),
            Capabilities::LAYOUT
        );

        let hello = Hello {
            version: ProtocolVersion::V1,
            capabilities: Capabilities(0b111),
            device: WireDeviceInfo {
                id: DeviceId([1; 32]),
                cert_fp: CertFingerprint([2; 32]),
                name: "desk".to_string(),
            },
        };
        // A minor-0 local peer still accepts the Hello (any minor is
        // compatible) and the result carries only the shared flags.
        let minor0 = ProtocolVersion { major: 1, minor: 0 };
        assert_eq!(
            hello.check_compatible(minor0, Capabilities::LAYOUT),
            Ok(Capabilities::LAYOUT)
        );
        assert_eq!(
            hello.check_compatible(minor0, Capabilities::default()),
            Ok(Capabilities::default())
        );
        // A minor-0 Hello checked against local V1 works the same way.
        let old_peer = Hello {
            version: minor0,
            capabilities: Capabilities::LAYOUT,
            ..hello.clone()
        };
        assert_eq!(
            old_peer.check_compatible(ProtocolVersion::V1, Capabilities(0b111)),
            Ok(Capabilities::LAYOUT)
        );
    }
}
