//! Identifiers and version values shared by every Yoink crate: device,
//! certificate and room ids, the protocol version and capability flags.
//! Ids are public values, not secrets, but `Debug` prints only a short
//! prefix so logs stay readable.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Number of leading hex characters shown by `Debug` and the short-prefix
/// helpers: 4 bytes, enough to tell a handful of devices apart in a log.
const SHORT_HEX_CHARS: usize = 8;

/// Identifies a device: the SHA-256 of its public key (spec 3.6).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId(pub [u8; 32]);

/// Identifies a device certificate: the SHA-256 of its DER encoding. This
/// is the value pinned in the trust store (spec 3.6).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CertFingerprint(pub [u8; 32]);

/// Identifies a room: 16 random bytes chosen by the host.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoomId(pub [u8; 16]);

/// The wire protocol version. Peers with a different `major` are refused
/// (spec 3.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolVersion {
    /// Incremented for incompatible changes.
    pub major: u16,
    /// Incremented for backwards-compatible changes.
    pub minor: u16,
}

impl ProtocolVersion {
    /// The first protocol version, now 1.6: minor 1 adds layout sync
    /// (phase 2), minor 2 host migration, minor 3 input sharing
    /// (phase 3), minor 4 floor control (phase 3b, ADR 0011), minor 5
    /// clipboard sharing (phase 4), minor 6 files (phase 5), minor 9 windows
    /// that a cursor pulls along (phase 7), minor 10 files that are sent (phase 8),
    /// minor 11 windows that fit the screen they are shown on (ADR 0026), minor 12
    /// a layout that members change too (ADR 0027), minor 13 whose
    /// sharing is paused, minor 14 the code at every PC; minor differences stay compatible.
    pub const V1: Self = Self {
        major: 1,
        minor: 14,
    };
}

/// A bit set of optional protocol features a device supports (spec 3.6).
/// The default value is the empty set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Capabilities(pub u64);

impl Capabilities {
    /// The device speaks layout sync (phase 2).
    pub const LAYOUT: Capabilities = Capabilities(0b1);

    /// The device speaks host migration (minor 2): it may be sent the
    /// `RoomSuccession`, `HostHandover` and `HostIs` messages, and only
    /// then.
    pub const MIGRATION: Capabilities = Capabilities(0b10);

    /// The device speaks input sharing (minor 3, phase 3): an input
    /// channel may be opened to it and `InputMessage`s exchanged, and
    /// only then.
    pub const INPUT: Capabilities = Capabilities(0b100);

    /// The device speaks floor control (minor 4, phase 3b, ADR 0011):
    /// it may be sent `InputMessage::Floor` updates, and only then.
    pub const FLOOR: Capabilities = Capabilities(0b1000);

    /// The device shares clipboards (minor 5, phase 4): it may be sent
    /// `ClipboardOffer`/`Fetch`/`Gone` messages and asked to open a
    /// clipboard-fetch channel, and only then.
    pub const CLIPBOARD: Capabilities = Capabilities(0b10000);

    /// The device copies files (phase 5): a file-transfer channel may be
    /// opened to it, and only then.
    pub const FILES: Capabilities = Capabilities(0b10_0000);

    /// The device takes files that a cursor carries (minor 7, phase 5): it
    /// may be sent `InputMessage::Grab` and `Carry`, and only then.
    pub const DRAG: Capabilities = Capabilities(0b100_0000);

    /// The device shows windows of others (minor 8, phase 6): the channel of
    /// a window may be opened to it, and only then.
    pub const WINDOWS: Capabilities = Capabilities(0b1000_0000);

    /// The device takes windows that a cursor pulls along (minor 9, phase 7):
    /// `Carried::Window`, `Home` and `Handed`, `InputMessage::GrabFor`,
    /// `WindowMessage::Pulled`, `Minimize`, `Carry` and `GoOn`, and
    /// `WindowInput::Beside` may be sent to it, and only then.
    pub const PULL: Capabilities = Capabilities(0b1_0000_0000);

    /// The device takes files into its Downloads folder (minor 10, phase 8): it may be
    /// sent `TakeFiles`, and only then.
    pub const SEND: Capabilities = Capabilities(0b10_0000_0000);

    /// The device knows of the scaling of windows (minor 11, ADR 0026): behind
    /// `WindowMessage::Show` it says `About` and expects it, and `WindowInput::Size` may
    /// be sent to it. Only then.
    pub const SIZE: Capabilities = Capabilities(0b100_0000_0000);

    /// The device lets members change the layout of a room it hosts (minor 12, ADR 0027): it
    /// may be sent `LayoutWish`, and only then.
    pub const ARRANGE: Capabilities = Capabilities(0b1000_0000_0000);

    /// The device knows of paused sharing (minor 13): `MemberStatus` may be sent
    /// to it, and only then.
    pub const STATUS: Capabilities = Capabilities(0b1_0000_0000_0000);

    /// The device shows the room's code to its user (minor 14): `RoomCode` may be
    /// sent to it, and only then.
    pub const CODE: Capabilities = Capabilities(0b10_0000_0000_0000);

    /// Whether every flag set in `other` is also set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// The flags set in both `self` and `other`.
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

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

/// Parses exactly `2 * N` hex digits. Any other length or character,
/// including whitespace, a sign or a `0x` prefix, gives `None`.
fn decode_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let digits = s.as_bytes();
    if digits.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    // The length check above leaves no remainder.
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, &[hi, lo]) in out.iter_mut().zip(pairs) {
        *byte = (hex_digit(hi)? << 4) | hex_digit(lo)?;
    }
    Some(out)
}

/// Serde visitor that reads an `N`-byte id from its hex string form.
struct HexVisitor<const N: usize>;

impl<const N: usize> de::Visitor<'_> for HexVisitor<N> {
    type Value = [u8; N];

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a string of exactly {} hexadecimal characters", N * 2)
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        // The message names the expected shape only; it never echoes the
        // input, which may be arbitrarily long.
        decode_hex(v).ok_or_else(|| {
            E::custom(format_args!(
                "expected a string of exactly {} hexadecimal characters",
                N * 2
            ))
        })
    }
}

/// Implements the hex helpers, `Debug`, `Display` and serde for a
/// fixed-size id newtype. `$short` names the 8-character prefix method.
macro_rules! impl_hex_id {
    ($name:ident, $len:literal, $short:ident) => {
        impl $name {
            /// The full id as lowercase hex, two characters per byte.
            pub fn to_hex(&self) -> String {
                encode_hex(&self.0)
            }

            /// Parses the full hex form. Upper and lower case digits are
            /// accepted; any other length or character gives `None`.
            pub fn from_hex(s: &str) -> Option<Self> {
                decode_hex::<$len>(s).map(Self)
            }

            /// The first 8 hex characters, for logs and compact labels.
            /// Not unique: never use it to look a value up.
            pub fn $short(&self) -> String {
                let mut hex = self.to_hex();
                hex.truncate(SHORT_HEX_CHARS);
                hex
            }
        }

        /// Prints the type name and the 8-character prefix only.
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(stringify!($name))?;
                f.write_str("(")?;
                write_hex(f, self.0.get(..SHORT_HEX_CHARS / 2).unwrap_or(&self.0))?;
                f.write_str("…)")
            }
        }

        /// Prints the full id as lowercase hex.
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write_hex(f, &self.0)
            }
        }

        /// A hex string in human-readable formats (JSON, TOML); the raw
        /// fixed-size byte array, with no length prefix, otherwise.
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                if serializer.is_human_readable() {
                    serializer.collect_str(self)
                } else {
                    self.0.serialize(serializer)
                }
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                if deserializer.is_human_readable() {
                    deserializer.deserialize_str(HexVisitor::<$len>).map(Self)
                } else {
                    <[u8; $len]>::deserialize(deserializer).map(Self)
                }
            }
        }
    };
}

impl_hex_id!(DeviceId, 32, short_hex);
impl_hex_id!(CertFingerprint, 32, prefix_hex);
impl_hex_id!(RoomId, 16, short_hex);

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use proptest::prelude::*;

    /// 32 distinct bytes: 0x00, 0x01, .. 0x1f.
    fn counting_bytes() -> [u8; 32] {
        let mut bytes = [0u8; 32];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = i as u8;
        }
        bytes
    }

    const COUNTING_HEX: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

    #[test]
    fn hex_roundtrips_and_from_hex_rejects_bad_input() {
        let device = DeviceId(counting_bytes());
        assert_eq!(device.to_hex(), COUNTING_HEX);
        assert_eq!(DeviceId::from_hex(COUNTING_HEX), Some(device));
        let fingerprint = CertFingerprint([0xab; 32]);
        assert_eq!(fingerprint.to_hex(), "ab".repeat(32));
        assert_eq!(
            CertFingerprint::from_hex(&fingerprint.to_hex()),
            Some(fingerprint)
        );
        let room = RoomId([0xf0; 16]);
        assert_eq!(room.to_hex(), "f0".repeat(16));
        assert_eq!(RoomId::from_hex(&room.to_hex()), Some(room));

        // Upper case is accepted and normalised to lower case.
        let upper = COUNTING_HEX.to_uppercase();
        assert_eq!(
            DeviceId::from_hex(&upper).map(|d| d.to_hex()),
            Some(COUNTING_HEX.to_string())
        );
        assert_eq!(RoomId::from_hex(&"F0".repeat(16)), Some(room));

        // Wrong length: empty, short, odd, long, the other id's size.
        assert_eq!(DeviceId::from_hex(""), None);
        assert_eq!(DeviceId::from_hex(&COUNTING_HEX[..62]), None);
        assert_eq!(DeviceId::from_hex(&COUNTING_HEX[..63]), None);
        assert_eq!(DeviceId::from_hex(&format!("{COUNTING_HEX}00")), None);
        assert_eq!(RoomId::from_hex(COUNTING_HEX), None);
        assert_eq!(RoomId::from_hex(""), None);
        assert_eq!(CertFingerprint::from_hex(&"ab".repeat(16)), None);

        // Right length, but not hex.
        let head63 = &COUNTING_HEX[..63];
        assert_eq!(DeviceId::from_hex(&"zz".repeat(32)), None);
        assert_eq!(DeviceId::from_hex(&format!("{head63}g")), None);
        assert_eq!(DeviceId::from_hex(&format!("+{head63}")), None);
        assert_eq!(DeviceId::from_hex(&format!(" {head63}")), None);
        assert_eq!(
            DeviceId::from_hex(&format!("0x{}", &COUNTING_HEX[..62])),
            None
        );
        // 64 and 32 bytes of UTF-8 that are not ASCII must not panic.
        assert_eq!(DeviceId::from_hex(&"é".repeat(32)), None);
        assert_eq!(RoomId::from_hex(&format!("{}00", "€".repeat(10))), None);
    }

    #[test]
    fn device_id_ordering_is_bytewise_and_deterministic() {
        let mut low = [0u8; 32];
        low[31] = 0xff;
        let mut mid = [0u8; 32];
        mid[0] = 0x01;
        let high = [0xff; 32];
        let (low, mid, high) = (DeviceId(low), DeviceId(mid), DeviceId(high));
        // The first byte is the most significant: 00..ff sorts before 01..00.
        assert!(low < mid);
        assert!(mid < high);
        assert_eq!(low.cmp(&low), std::cmp::Ordering::Equal);

        // Both peers resolve a duplicate connection the same way, whatever
        // order they saw the ids in.
        let mut a = vec![high, low, mid];
        let mut b = vec![mid, high, low];
        a.sort();
        b.sort();
        assert_eq!(a, vec![low, mid, high]);
        assert_eq!(a, b);
        // Ordering agrees with the ordering of the hex text.
        assert!(low.to_hex() < mid.to_hex() && mid.to_hex() < high.to_hex());
    }

    #[test]
    fn debug_prints_only_short_prefix_and_display_prints_full_hex() {
        let mut bytes = counting_bytes();
        bytes[..4].copy_from_slice(&[0x1a, 0x2b, 0x3c, 0x4d]);
        let device = DeviceId(bytes);
        let fingerprint = CertFingerprint(bytes);
        let mut room_bytes = [0x99u8; 16];
        room_bytes[..4].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        let room = RoomId(room_bytes);

        assert_eq!(device.short_hex(), "1a2b3c4d");
        assert_eq!(fingerprint.prefix_hex(), "1a2b3c4d");
        assert_eq!(room.short_hex(), "deadbeef");

        assert_eq!(format!("{device:?}"), "DeviceId(1a2b3c4d…)");
        assert_eq!(format!("{fingerprint:?}"), "CertFingerprint(1a2b3c4d…)");
        assert_eq!(format!("{room:?}"), "RoomId(deadbeef…)");
        // Pretty-printing does not expand it either.
        assert_eq!(format!("{device:#?}"), "DeviceId(1a2b3c4d…)");

        assert_eq!(device.to_string(), device.to_hex());
        assert_eq!(device.to_string().len(), 64);
        assert_eq!(fingerprint.to_string(), fingerprint.to_hex());
        assert_eq!(room.to_string(), "deadbeef999999999999999999999999");
    }

    #[test]
    fn json_uses_hex_strings_and_rejects_malformed_hex() {
        use std::collections::BTreeMap;

        let device = DeviceId(counting_bytes());
        let json = serde_json::to_string(&device).unwrap();
        assert_eq!(json, format!("\"{COUNTING_HEX}\""));
        assert_eq!(serde_json::from_str::<DeviceId>(&json).unwrap(), device);

        let room = RoomId([0x5a; 16]);
        let json = serde_json::to_string(&room).unwrap();
        assert_eq!(json, format!("\"{}\"", "5a".repeat(16)));
        assert_eq!(serde_json::from_str::<RoomId>(&json).unwrap(), room);

        let fingerprint = CertFingerprint([0xc3; 32]);
        let json = serde_json::to_string(&fingerprint).unwrap();
        assert_eq!(json, format!("\"{}\"", "c3".repeat(32)));
        assert_eq!(
            serde_json::from_str::<CertFingerprint>(&json).unwrap(),
            fingerprint
        );

        // Ids work as JSON object keys (stores are keyed by id).
        let map = BTreeMap::from([(device, 7u8)]);
        let json = serde_json::to_string(&map).unwrap();
        assert_eq!(json, format!("{{\"{COUNTING_HEX}\":7}}"));
        assert_eq!(
            serde_json::from_str::<BTreeMap<DeviceId, u8>>(&json).unwrap(),
            map
        );

        // Upper case input is accepted.
        let upper = format!("\"{}\"", COUNTING_HEX.to_uppercase());
        assert_eq!(serde_json::from_str::<DeviceId>(&upper).unwrap(), device);

        // Malformed input is an error, never a panic.
        for bad in [
            "\"\"".to_string(),
            "\"abcd\"".to_string(),
            format!("\"{}\"", &COUNTING_HEX[..63]),
            format!("\"{COUNTING_HEX}0\""),
            format!("\"{}\"", "zz".repeat(32)),
            format!("\"{}\"", "é".repeat(32)),
            "12".to_string(),
            "null".to_string(),
            "[0,1,2]".to_string(),
        ] {
            assert!(
                serde_json::from_str::<DeviceId>(&bad).is_err(),
                "accepted {bad}"
            );
        }
        assert!(serde_json::from_str::<RoomId>(&format!("\"{COUNTING_HEX}\"")).is_err());
        assert!(serde_json::from_str::<CertFingerprint>("\"xyz\"").is_err());
    }

    #[test]
    fn postcard_uses_fixed_width_bytes() {
        let device = DeviceId(counting_bytes());
        let bytes = postcard::to_allocvec(&device).unwrap();
        assert_eq!(bytes.len(), 32);
        assert_eq!(bytes, counting_bytes());
        assert_eq!(postcard::from_bytes::<DeviceId>(&bytes).unwrap(), device);
        // Same encoding serde gives a plain `[u8; 32]`.
        assert_eq!(bytes, postcard::to_allocvec(&counting_bytes()).unwrap());

        let fingerprint = CertFingerprint([0x77; 32]);
        let bytes = postcard::to_allocvec(&fingerprint).unwrap();
        assert_eq!(bytes, [0x77; 32]);
        assert_eq!(
            postcard::from_bytes::<CertFingerprint>(&bytes).unwrap(),
            fingerprint
        );

        let room = RoomId([0xee; 16]);
        let bytes = postcard::to_allocvec(&room).unwrap();
        assert_eq!(bytes.len(), 16);
        assert_eq!(bytes, [0xee; 16]);
        assert_eq!(postcard::from_bytes::<RoomId>(&bytes).unwrap(), room);

        // Truncated input is an error, never a panic.
        assert!(postcard::from_bytes::<DeviceId>(&[0u8; 31]).is_err());
        assert!(postcard::from_bytes::<RoomId>(&[0u8; 15]).is_err());
        assert!(postcard::from_bytes::<RoomId>(&[]).is_err());
    }

    #[test]
    fn capabilities_contains_and_intersection() {
        let none = Capabilities::default();
        assert_eq!(none, Capabilities(0));
        let a = Capabilities(0b0011);
        let b = Capabilities(0b0110);

        assert!(a.contains(Capabilities(0b0001)));
        assert!(a.contains(a));
        assert!(!a.contains(b));
        assert!(!a.contains(Capabilities(0b0100)));
        // Every set contains the empty set; the empty set contains only itself.
        assert!(a.contains(none));
        assert!(none.contains(none));
        assert!(!none.contains(a));

        assert_eq!(a.intersection(b), Capabilities(0b0010));
        assert_eq!(b.intersection(a), Capabilities(0b0010));
        assert_eq!(a.intersection(none), none);
        assert_eq!(a.intersection(a), a);
        assert_eq!(
            Capabilities(u64::MAX).intersection(Capabilities(1 << 63)),
            Capabilities(1 << 63)
        );

        // Both are usable in constants.
        const COMMON: Capabilities = Capabilities(0b0011).intersection(Capabilities(0b0110));
        const { assert!(COMMON.contains(Capabilities(0b0010))) };
        assert_eq!(COMMON, Capabilities(0b0010));
    }

    #[test]
    fn protocol_minor_6_advertises_input_floor_clipboard_and_files() {
        use crate::{Hello, WireDeviceInfo};

        // Clipboard sharing (phase 4) made minor 5, files (phase 5) minor 6.
        let now = ProtocolVersion {
            major: 1,
            minor: 14,
        };
        assert_eq!(ProtocolVersion::V1, now);
        assert_eq!(Capabilities::CLIPBOARD, Capabilities(0b1_0000));
        assert_eq!(Capabilities::FILES, Capabilities(0b10_0000));
        assert_eq!(Capabilities::DRAG, Capabilities(0b100_0000));
        assert_eq!(Capabilities::WINDOWS, Capabilities(0b1000_0000));
        assert_eq!(Capabilities::PULL, Capabilities(0b1_0000_0000));
        assert_eq!(Capabilities::SIZE, Capabilities(0b100_0000_0000));
        assert_eq!(Capabilities::ARRANGE, Capabilities(0b1000_0000_0000));
        assert_eq!(Capabilities::STATUS, Capabilities(0b1_0000_0000_0000));
        assert_eq!(Capabilities::CODE, Capabilities(0b10_0000_0000_0000));
        // The next free flags after LAYOUT, MIGRATION and INPUT.
        assert_eq!(Capabilities::INPUT, Capabilities(0b100));
        assert_eq!(Capabilities::FLOOR, Capabilities(0b1000));
        assert_eq!(Capabilities::LAYOUT, Capabilities(0b001));
        assert_eq!(Capabilities::MIGRATION, Capabilities(0b010));

        let hello = |major: u16, minor: u16, caps: Capabilities| Hello {
            version: ProtocolVersion { major, minor },
            capabilities: caps,
            device: WireDeviceInfo {
                id: DeviceId([1; 32]),
                cert_fp: CertFingerprint([2; 32]),
                name: "desk".to_string(),
            },
        };
        let all = Capabilities(
            Capabilities::LAYOUT.0
                | Capabilities::MIGRATION.0
                | Capabilities::INPUT.0
                | Capabilities::FLOOR.0,
        );
        let pre_input = Capabilities(Capabilities::LAYOUT.0 | Capabilities::MIGRATION.0);

        // Two input peers share every flag, INPUT and FLOOR included.
        assert_eq!(
            hello(1, 4, all).check_compatible(ProtocolVersion::V1, all),
            Ok(all)
        );
        // Gating: a 1.2 peer's Hello negotiates the common flags without
        // INPUT, so an input channel must never be opened to it.
        let shared = hello(1, 2, pre_input)
            .check_compatible(ProtocolVersion::V1, all)
            .unwrap();
        assert_eq!(shared, pre_input);
        assert!(!shared.contains(Capabilities::INPUT));
        // The same drop happens when the 1.2 *local* side checks a 1.3
        // peer advertising INPUT.
        let shared = hello(1, 3, all)
            .check_compatible(ProtocolVersion { major: 1, minor: 2 }, pre_input)
            .unwrap();
        assert_eq!(shared, pre_input);
        assert!(!shared.contains(Capabilities::INPUT));
        // A 1.3 peer that does not advertise INPUT gets no INPUT either.
        let shared = hello(1, 3, pre_input)
            .check_compatible(ProtocolVersion::V1, all)
            .unwrap();
        assert!(!shared.contains(Capabilities::INPUT));
        // A minor-3 peer (input sharing, pre-floor) shares INPUT but not
        // FLOOR: it must never be sent `InputMessage::Floor`.
        let input_only = Capabilities(all.0 & !Capabilities::FLOOR.0);
        let shared = hello(1, 3, input_only)
            .check_compatible(ProtocolVersion::V1, all)
            .unwrap();
        assert!(shared.contains(Capabilities::INPUT));
        assert!(!shared.contains(Capabilities::FLOOR));
    }

    proptest! {
        #[test]
        fn ids_roundtrip_through_hex_json_and_postcard(
            wide in any::<[u8; 32]>(),
            narrow in any::<[u8; 16]>(),
        ) {
            let device = DeviceId(wide);
            let fingerprint = CertFingerprint(wide);
            let room = RoomId(narrow);

            // Hex.
            let hex = device.to_hex();
            prop_assert_eq!(hex.len(), 64);
            prop_assert!(hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
            prop_assert_eq!(DeviceId::from_hex(&hex), Some(device));
            prop_assert_eq!(DeviceId::from_hex(&hex.to_uppercase()), Some(device));
            prop_assert_eq!(CertFingerprint::from_hex(&fingerprint.to_hex()), Some(fingerprint));
            prop_assert_eq!(room.to_hex().len(), 32);
            prop_assert_eq!(RoomId::from_hex(&room.to_hex()), Some(room));
            prop_assert_eq!(device.to_string(), hex.clone());
            prop_assert_eq!(device.short_hex(), &hex[..8]);
            prop_assert_eq!(fingerprint.prefix_hex(), &hex[..8]);

            // JSON.
            let json = serde_json::to_string(&device).unwrap();
            prop_assert_eq!(&json, &format!("\"{hex}\""));
            prop_assert_eq!(serde_json::from_str::<DeviceId>(&json).unwrap(), device);
            let json = serde_json::to_string(&fingerprint).unwrap();
            prop_assert_eq!(serde_json::from_str::<CertFingerprint>(&json).unwrap(), fingerprint);
            let json = serde_json::to_string(&room).unwrap();
            prop_assert_eq!(serde_json::from_str::<RoomId>(&json).unwrap(), room);

            // Postcard.
            let bytes = postcard::to_allocvec(&device).unwrap();
            prop_assert_eq!(&bytes[..], &wide[..]);
            prop_assert_eq!(postcard::from_bytes::<DeviceId>(&bytes).unwrap(), device);
            let bytes = postcard::to_allocvec(&fingerprint).unwrap();
            prop_assert_eq!(&bytes[..], &wide[..]);
            prop_assert_eq!(postcard::from_bytes::<CertFingerprint>(&bytes).unwrap(), fingerprint);
            let bytes = postcard::to_allocvec(&room).unwrap();
            prop_assert_eq!(&bytes[..], &narrow[..]);
            prop_assert_eq!(postcard::from_bytes::<RoomId>(&bytes).unwrap(), room);
        }

        #[test]
        fn from_hex_never_panics_on_arbitrary_text(text in ".{0,80}") {
            if let Some(id) = DeviceId::from_hex(&text) {
                prop_assert_eq!(id.to_hex(), text.to_lowercase());
            }
            if let Some(id) = RoomId::from_hex(&text) {
                prop_assert_eq!(id.to_hex(), text.to_lowercase());
            }
        }
    }
}
