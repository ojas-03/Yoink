//! Core layout types (spec 3.5): ids, pixel geometry, monitors, edge
//! spans, links, the layout itself and the display map.
//!
//! All coordinates are physical pixels in the owning device's
//! virtual-desktop space and may be negative.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Number of leading hex characters shown by `Debug` and `short_hex`:
/// 4 bytes, enough to tell a handful of devices apart in a log.
const SHORT_HEX_CHARS: usize = 8;

/// Identifies a device: the SHA-256 of its public key (spec 3.6). This
/// mirrors `yoink_proto::DeviceId`; the crates stay free of each other,
/// so each defines its own copy in the same style: a hex string in
/// human-readable formats, the raw 32 bytes elsewhere, and a `Debug`
/// that prints only a short prefix.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId(pub [u8; 32]);

/// Writes `bytes` as lowercase hex, two characters per byte.
fn write_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    bytes.iter().try_for_each(|b| write!(f, "{b:02x}"))
}

/// Lowercase hex of `bytes`, two characters per byte.
fn encode_hex(bytes: &[u8]) -> String {
    use fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        // Writing to a `String` cannot fail.
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// The value of one ASCII hex digit, either case.
fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Parses exactly 64 hex digits. Any other length or character,
/// including whitespace, a sign or a `0x` prefix, gives `None`.
fn decode_hex(s: &str) -> Option<[u8; 32]> {
    let digits = s.as_bytes();
    if digits.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    // The length check above leaves no remainder.
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, &[hi, lo]) in out.iter_mut().zip(pairs) {
        *byte = (hex_digit(hi)? << 4) | hex_digit(lo)?;
    }
    Some(out)
}

/// Serde visitor that reads a 32-byte id from its hex string form.
struct HexVisitor;

impl de::Visitor<'_> for HexVisitor {
    type Value = [u8; 32];

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string of exactly 64 hexadecimal characters")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        // The message names the expected shape only; it never echoes the
        // input, which may be arbitrarily long.
        decode_hex(v)
            .ok_or_else(|| E::custom("expected a string of exactly 64 hexadecimal characters"))
    }
}

impl DeviceId {
    /// The full id as lowercase hex, two characters per byte.
    pub fn to_hex(&self) -> String {
        encode_hex(&self.0)
    }

    /// Parses the full hex form. Upper and lower case digits are
    /// accepted; any other length or character gives `None`.
    pub fn from_hex(s: &str) -> Option<Self> {
        decode_hex(s).map(Self)
    }

    /// The first 8 hex characters, for logs and compact labels.
    /// Not unique: never use it to look a value up.
    pub fn short_hex(&self) -> String {
        let mut hex = self.to_hex();
        hex.truncate(SHORT_HEX_CHARS);
        hex
    }
}

/// Prints the type name and the 8-character prefix only.
impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DeviceId(")?;
        write_hex(f, self.0.get(..SHORT_HEX_CHARS / 2).unwrap_or(&self.0))?;
        f.write_str("…)")
    }
}

/// Prints the full id as lowercase hex.
impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

/// A hex string in human-readable formats (JSON, TOML); the raw
/// fixed-size byte array, with no length prefix, otherwise.
impl Serialize for DeviceId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.collect_str(self)
        } else {
            self.0.serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for DeviceId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            deserializer.deserialize_str(HexVisitor).map(Self)
        } else {
            <[u8; 32]>::deserialize(deserializer).map(Self)
        }
    }
}

/// A monitor id that is stable across reboots (see phase 2 display
/// enumeration). The string contents are opaque to this crate.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct MonitorId(pub String);

/// Identifies a link inside a layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LinkId(pub u64);

/// Which edge of a monitor a link attaches to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Side {
    /// The left (west) edge.
    Left,
    /// The right (east) edge.
    Right,
    /// The top (north) edge.
    Top,
    /// The bottom (south) edge.
    Bottom,
}

impl Side {
    /// The edge opposite this one (left with right, top with bottom).
    /// Links may join any pair of sides; this only describes geometry.
    pub const fn opposite(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
            Side::Top => Side::Bottom,
            Side::Bottom => Side::Top,
        }
    }

    /// Whether `other` is the side opposite this one. Geometric only —
    /// validation no longer requires opposite sides.
    pub const fn is_opposite(self, other: Side) -> bool {
        matches!(
            (self, other),
            (Side::Left, Side::Right)
                | (Side::Right, Side::Left)
                | (Side::Top, Side::Bottom)
                | (Side::Bottom, Side::Top)
        )
    }
}

/// A point in physical pixels, virtual-desktop space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PxPoint {
    /// Horizontal coordinate.
    pub x: i32,
    /// Vertical coordinate.
    pub y: i32,
}

/// A movement in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PxVector {
    /// Horizontal component.
    pub dx: i32,
    /// Vertical component.
    pub dy: i32,
}

/// A rectangle in physical pixels, virtual-desktop space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PxRect {
    /// Left edge (inclusive).
    pub left: i32,
    /// Top edge (inclusive).
    pub top: i32,
    /// Right edge (inclusive for [`PxRect::contains`]).
    pub right: i32,
    /// Bottom edge (inclusive for [`PxRect::contains`]).
    pub bottom: i32,
}

impl PxRect {
    /// Whether the rect has positive area: `right > left` and
    /// `bottom > top`.
    pub const fn is_valid(&self) -> bool {
        self.right > self.left && self.bottom > self.top
    }

    /// `right - left`, saturating on extreme inputs.
    pub const fn width(&self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    /// `bottom - top`, saturating on extreme inputs.
    pub const fn height(&self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    /// Whether `p` lies inside the rect, edges included.
    pub const fn contains(&self, p: PxPoint) -> bool {
        p.x >= self.left && p.x <= self.right && p.y >= self.top && p.y <= self.bottom
    }

    /// The midpoint, computed in `i64` so extreme rects cannot overflow.
    /// Odd halves round down (towards `left`/`top`), even for negative
    /// coordinates.
    pub fn center(&self) -> PxPoint {
        PxPoint {
            x: (i64::from(self.left) + i64::from(self.right)).div_euclid(2) as i32,
            y: (i64::from(self.top) + i64::from(self.bottom)).div_euclid(2) as i32,
        }
    }
}

/// One physical monitor of a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Monitor {
    /// Stable monitor id.
    pub id: MonitorId,
    /// Bounds in physical pixels, virtual-desktop space; may be negative.
    pub rect: PxRect,
    /// DPI scale in percent: 100 = 96 DPI.
    pub scale_percent: u16,
    /// Whether this is the device's primary monitor.
    pub primary: bool,
}

/// A fraction of an edge, measured top-to-bottom or left-to-right.
/// Fixed point so that layouts are exactly comparable and serialisable
/// (spec 3.5): `0` is the start of the edge, `u16::MAX` the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Span {
    /// Inclusive start fraction, `0..=u16::MAX`.
    pub start: u16,
    /// Inclusive end fraction, `0..=u16::MAX`; must be `> start`.
    pub end: u16,
}

impl Span {
    /// The whole edge.
    pub const FULL: Span = Span {
        start: 0,
        end: u16::MAX,
    };

    /// Whether `start < end` (a zero-length or inverted span is invalid).
    pub const fn is_valid(&self) -> bool {
        self.start < self.end
    }

    /// Whether the two spans share any fraction. Spans that only touch
    /// (`a.end == b.start`) do not overlap.
    pub const fn overlaps(&self, other: &Span) -> bool {
        self.start < other.end && other.start < self.end
    }

    /// Maps the fraction to pixels along an edge of `edge_len` pixels,
    /// round-half-up: `(frac * edge_len + u16::MAX / 2) / u16::MAX`,
    /// computed in `i64` so every device gets identical results.
    /// `edge_len <= 0` returns `(0, 0)`.
    pub fn to_px(&self, edge_len: i32) -> (i32, i32) {
        const DENOM: i64 = u16::MAX as i64;
        const HALF: i64 = DENOM / 2;
        if edge_len <= 0 {
            return (0, 0);
        }
        let len = i64::from(edge_len);
        let frac_to_px = |frac: u16| -> i32 {
            ((i64::from(frac) * len + HALF) / DENOM).clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                as i32
        };
        (frac_to_px(self.start), frac_to_px(self.end))
    }
}

/// One end of a link: a span on one side of one monitor of one device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeRef {
    /// The device owning the monitor.
    pub device: DeviceId,
    /// The monitor whose edge is used.
    pub monitor: MonitorId,
    /// Which edge of the monitor.
    pub side: Side,
    /// The fraction of the edge the link occupies.
    pub span: Span,
}

/// Whether a link can be traversed in one direction or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    /// The cursor may cross at either end.
    Both,
    /// The cursor may only cross from `a` to `b`.
    AToB,
}

/// A link joining an edge span of one device's monitor to an edge span
/// of another device's monitor (spec 3.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// Unique inside the layout.
    pub id: LinkId,
    /// Source end; for [`Direction::AToB`] this is the only end a cursor
    /// may leave from.
    pub a: EdgeRef,
    /// Target end.
    pub b: EdgeRef,
    /// Which directions the link may be crossed in.
    pub direction: Direction,
}

/// A node position in the layout diagram (editor space, arbitrary unit).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DiagramPoint {
    /// Horizontal coordinate.
    pub x: f32,
    /// Vertical coordinate.
    pub y: f32,
}

/// A device node's size in diagram space: monitor extents scaled by the
/// UI. Layout math needs only positions and sizes, never pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DiagramSize {
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

/// A rectangle in diagram space: a node's top-left corner plus its
/// size. The editor produces node rects (monitor union × node scale)
/// and hands them to layout helpers such as
/// `suggest::suggest_links`, so this crate stays UI-free.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DiagramRect {
    /// Top-left corner in diagram units.
    pub origin: DiagramPoint,
    /// Width and height in diagram units.
    pub size: DiagramSize,
}

/// The room's monitor layout: links between device edges and where each
/// device sits in the editor diagram (spec 3.5).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Layout {
    /// Increases by one per accepted change.
    pub revision: u64,
    /// All links between devices, including broken ones (missing
    /// devices or monitors are kept until they return).
    pub links: Vec<Link>,
    /// Cosmetic positions for the editor diagram, keyed by device.
    pub positions: BTreeMap<DeviceId, DiagramPoint>,
}

impl Layout {
    /// The next free link id: the highest existing id plus one, or
    /// [`LinkId`] `1` when the layout has no links. Deterministic so
    /// every device derives the same id; saturates at `u64::MAX`.
    pub fn next_link_id(&self) -> LinkId {
        let max = self.links.iter().map(|l| l.id.0).max();
        LinkId(max.map_or(1, |m| m.saturating_add(1)))
    }
}

/// The monitors of every device in the room, keyed by device (spec 3.5).
/// Received over the wire or enumerated locally; this crate only reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayMap {
    map: BTreeMap<DeviceId, Vec<Monitor>>,
}

impl DisplayMap {
    /// An empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the monitor list for `device`.
    pub fn set(&mut self, device: DeviceId, monitors: Vec<Monitor>) {
        self.map.insert(device, monitors);
    }

    /// The monitors of `device`, or `None` if the device is absent.
    pub fn get(&self, device: &DeviceId) -> Option<&[Monitor]> {
        self.map.get(device).map(Vec::as_slice)
    }

    /// Drops `device` from the map.
    pub fn remove(&mut self, device: &DeviceId) {
        self.map.remove(device);
    }

    /// Iterates every device and its monitors in `DeviceId` order.
    pub fn iter(&self) -> impl Iterator<Item = (&DeviceId, &[Monitor])> {
        self.map.iter().map(|(k, v)| (k, v.as_slice()))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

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

    /// Postcard and JSON round-trips must both reproduce `v` exactly.
    fn roundtrip<T>(v: &T)
    where
        T: Serialize + serde::de::DeserializeOwned + fmt::Debug + PartialEq,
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

    #[test]
    fn px_rect_validity_and_contains() {
        let r = PxRect {
            left: -1920,
            top: -100,
            right: 0,
            bottom: 980,
        };
        assert!(r.is_valid());
        assert_eq!(r.width(), 1920);
        assert_eq!(r.height(), 1080);
        assert_eq!(r.center(), PxPoint { x: -960, y: 440 });

        // `contains` is inclusive on every edge, negative coords included.
        for p in [
            PxPoint { x: -1920, y: -100 },
            PxPoint { x: 0, y: 980 },
            PxPoint { x: -960, y: 440 },
            PxPoint { x: 0, y: -100 },
        ] {
            assert!(r.contains(p), "{p:?}");
        }
        for p in [
            PxPoint { x: -1921, y: 440 },
            PxPoint { x: 1, y: 440 },
            PxPoint { x: -960, y: -101 },
            PxPoint { x: -960, y: 981 },
        ] {
            assert!(!r.contains(p), "{p:?}");
        }

        // Zero-area and inverted rects are invalid.
        for bad in [
            PxRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 10,
            },
            PxRect {
                left: 10,
                top: 0,
                right: 0,
                bottom: 10,
            },
            PxRect {
                left: 0,
                top: 0,
                right: 10,
                bottom: 0,
            },
            PxRect {
                left: 0,
                top: 10,
                right: 10,
                bottom: 0,
            },
        ] {
            assert!(!bad.is_valid(), "{bad:?}");
        }
        // A 1 px rect is valid and contains only its own bounds.
        let dot = PxRect {
            left: -5,
            top: -5,
            right: -4,
            bottom: -4,
        };
        assert!(dot.is_valid());
        assert_eq!((dot.width(), dot.height()), (1, 1));
        assert_eq!(dot.center(), PxPoint { x: -5, y: -5 });
    }

    #[test]
    fn span_validity_overlap_and_px_mapping() {
        assert!(Span::FULL.is_valid());
        assert_eq!(
            Span::FULL,
            Span {
                start: 0,
                end: u16::MAX
            }
        );
        assert!(Span { start: 0, end: 1 }.is_valid());
        assert!(!Span { start: 1, end: 1 }.is_valid());
        assert!(
            !Span {
                start: 100,
                end: 50
            }
            .is_valid()
        );

        // Touching spans do not overlap; shared fractions do.
        assert!(!Span { start: 0, end: 100 }.overlaps(&Span {
            start: 100,
            end: 200
        }));
        assert!(Span { start: 0, end: 100 }.overlaps(&Span {
            start: 99,
            end: 200
        }));
        assert!(Span::FULL.overlaps(&Span { start: 1, end: 2 }));
        assert!(
            !Span {
                start: 300,
                end: 400
            }
            .overlaps(&Span { start: 0, end: 300 })
        );

        // Round-half-up fixed point on a 1000 px edge (spec 3.5).
        assert_eq!(Span::FULL.to_px(1000), (0, 1000));
        assert_eq!(
            Span {
                start: 0,
                end: 32768
            }
            .to_px(1000),
            (0, 500)
        );
        assert_eq!(
            Span {
                start: 32768,
                end: u16::MAX
            }
            .to_px(1000),
            (500, 1000)
        );

        // Degenerate edges map to (0, 0), never panic or wrap.
        assert_eq!(Span::FULL.to_px(0), (0, 0));
        assert_eq!(Span::FULL.to_px(-5), (0, 0));

        // Any fraction stays inside the edge.
        let (s, e) = Span {
            start: 12345,
            end: 54321,
        }
        .to_px(1920);
        assert!((0..=1920).contains(&s) && (0..=1920).contains(&e) && s < e);
    }

    #[test]
    fn serde_roundtrip_for_every_public_type() {
        let dev_a = device(0x11);
        let dev_b = device(0x22);
        roundtrip(&dev_a);
        // DeviceId is a hex string in JSON and raw 32 bytes in postcard,
        // matching yoink-proto's DeviceId wire form.
        assert_eq!(
            serde_json::to_string(&DeviceId([0xab; 32])).unwrap(),
            format!("\"{}\"", "ab".repeat(32))
        );
        assert_eq!(postcard::to_allocvec(&device(0xab)).unwrap().len(), 32);

        roundtrip(&MonitorId("\\\\.\\DISPLAY1".to_string()));
        roundtrip(&LinkId(42));
        for side in [Side::Left, Side::Right, Side::Top, Side::Bottom] {
            roundtrip(&side);
        }
        roundtrip(&PxPoint { x: -10, y: 20 });
        roundtrip(&PxVector { dx: -1, dy: 2 });
        roundtrip(&PxRect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        });
        roundtrip(&monitor("m1", -1920, 0, 0, 1080));
        roundtrip(&Span::FULL);
        roundtrip(&Span {
            start: 100,
            end: 200,
        });
        roundtrip(&edge(0x11, "m1", Side::Right, Span::FULL));
        for direction in [Direction::Both, Direction::AToB] {
            roundtrip(&direction);
        }
        roundtrip(&link(
            7,
            edge(0x11, "m1", Side::Right, Span::FULL),
            edge(
                0x22,
                "m1",
                Side::Left,
                Span {
                    start: 100,
                    end: 60000,
                },
            ),
            Direction::Both,
        ));
        roundtrip(&DiagramPoint { x: -1.5, y: 2.5 });
        roundtrip(&DiagramSize { w: 320.0, h: 200.0 });

        let mut displays = DisplayMap::new();
        displays.set(dev_a, vec![monitor("m1", 0, 0, 1920, 1080)]);
        displays.set(dev_b, vec![monitor("m1", 0, 0, 1000, 800)]);
        roundtrip(&displays);

        let mut positions = BTreeMap::new();
        positions.insert(dev_a, DiagramPoint { x: 0.0, y: 0.0 });
        positions.insert(dev_b, DiagramPoint { x: 460.0, y: 0.0 });
        let layout = Layout {
            revision: 9,
            links: vec![link(
                1,
                edge(0x11, "m1", Side::Right, Span::FULL),
                edge(0x22, "m1", Side::Left, Span::FULL),
                Direction::Both,
            )],
            positions,
        };
        roundtrip(&layout);
        // Positions are keyed by DeviceId: JSON must use the hex string
        // form as the object key so the map survives serde_json.
        let json = serde_json::to_string(&layout.positions).unwrap();
        assert!(json.contains(&dev_a.to_hex()), "{json}");
    }

    #[test]
    fn layout_next_link_id_deterministic() {
        let mut layout = Layout::default();
        assert_eq!(layout.next_link_id(), LinkId(1));

        let a = edge(1, "m1", Side::Right, Span::FULL);
        let b = edge(2, "m1", Side::Left, Span::FULL);
        for id in [3, 1, 7] {
            layout
                .links
                .push(link(id, a.clone(), b.clone(), Direction::Both));
        }
        // Max + 1, whatever order the links are stored in.
        assert_eq!(layout.next_link_id(), LinkId(8));
        layout.links.reverse();
        assert_eq!(layout.next_link_id(), LinkId(8));
        // Recompute after removal: deterministic, not a counter.
        layout.links.retain(|l| l.id != LinkId(7));
        assert_eq!(layout.next_link_id(), LinkId(4));
    }

    #[test]
    fn device_id_hex_debug_and_ordering() {
        let mut bytes = [0u8; 32];
        bytes[..4].copy_from_slice(&[0x1a, 0x2b, 0x3c, 0x4d]);
        let id = DeviceId(bytes);

        // Hex helpers and the short-prefix Debug form shared with
        // yoink-proto's ids.
        assert_eq!(id.short_hex(), "1a2b3c4d");
        assert_eq!(format!("{id:?}"), "DeviceId(1a2b3c4d…)");
        assert_eq!(format!("{id:#?}"), "DeviceId(1a2b3c4d…)");
        assert_eq!(id.to_hex().len(), 64);
        assert_eq!(DeviceId::from_hex(&id.to_hex()), Some(id));
        assert_eq!(DeviceId::from_hex(&id.to_hex().to_uppercase()), Some(id));
        for bad in ["", "xyz", &id.to_hex()[..62], &id.to_hex()[..63]] {
            assert_eq!(DeviceId::from_hex(bad), None, "{bad}");
        }

        // Ordering is bytewise: byte 0 is most significant. Both peers
        // resolve ties the same way regardless of the order they saw ids.
        let low = DeviceId([0x00; 32]);
        let mid = DeviceId([0x01; 32]);
        let high = DeviceId([0xff; 32]);
        assert!(low < mid && mid < high);
        let mut v = vec![high, low, mid];
        v.sort();
        assert_eq!(v, vec![low, mid, high]);
    }

    #[test]
    fn side_opposite_pairs() {
        assert_eq!(Side::Left.opposite(), Side::Right);
        assert_eq!(Side::Right.opposite(), Side::Left);
        assert_eq!(Side::Top.opposite(), Side::Bottom);
        assert_eq!(Side::Bottom.opposite(), Side::Top);
        assert!(Side::Left.is_opposite(Side::Right));
        assert!(Side::Top.is_opposite(Side::Bottom));
        assert!(!Side::Left.is_opposite(Side::Top));
        assert!(!Side::Left.is_opposite(Side::Left));
    }

    #[test]
    fn display_map_set_get_remove_and_iterates_in_order() {
        let mut map = DisplayMap::new();
        assert!(map.get(&device(1)).is_none());
        assert_eq!(map.iter().count(), 0);

        let m = monitor("m1", 0, 0, 1920, 1080);
        map.set(device(2), vec![m.clone()]);
        map.set(
            device(1),
            vec![m.clone(), monitor("m2", 1920, 0, 3000, 800)],
        );
        assert_eq!(map.get(&device(2)), Some([m.clone()].as_slice()));
        assert_eq!(map.get(&device(1)).unwrap().len(), 2);

        // Iteration follows DeviceId ordering, not insertion order.
        let keys: Vec<DeviceId> = map.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec![device(1), device(2)]);

        // `set` replaces, `remove` drops.
        map.set(device(2), vec![]);
        assert_eq!(map.get(&device(2)), Some([].as_slice()));
        map.remove(&device(1));
        assert!(map.get(&device(1)).is_none());
        assert_eq!(map.iter().count(), 1);
    }
}
