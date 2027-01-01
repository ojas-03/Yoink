//! The succession record (ADR 0009): who takes over a room when its host
//! goes away.
//!
//! Join order is the roster order: a host only appends to or removes from
//! its roster, never reorders it. The rank order of a roster is the
//! original host first (when it is in the roster and not hosting), then
//! every other member that speaks host migration, in roster order, with
//! the current host left out. The host sends this order to its migration
//! members in a `RoomSuccession`; a member keeps the record only if it
//! matches the order it derives from its own copy of the roster.
//!
//! Everything here is pure: no I/O, no clock.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;

use yoink_proto::{
    Capabilities, CertFingerprint, DEFAULT_DEVICE_NAME, DeviceId, MAX_INHERITED_REMEMBERED,
    MAX_MEMBER_ADDRS, MAX_SUCCESSION_CANDIDATES, WireDeviceInfo, WireRememberedDevice,
    WireSuccession, sanitize_name_or_default,
};

use crate::room::{MemberInfo, cap_addrs};

/// A succession record checked against a roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Succession {
    /// The roster revision the record belongs to.
    pub revision: u64,
    /// The device that created the room, with a sanitised name.
    pub original_host: WireDeviceInfo,
    /// Where the original host was last reached, at most
    /// [`MAX_MEMBER_ADDRS`].
    pub original_host_addrs: Vec<SocketAddr>,
    /// Members that may take over, best first; the host is left out.
    pub candidates: Vec<DeviceId>,
    /// The original host's remembered devices, at most
    /// [`MAX_INHERITED_REMEMBERED`], no duplicate ids.
    pub remembered: Vec<WireRememberedDevice>,
}

/// The rank order of `roster` (see the module docs): `original` first if
/// it is a member that is not hosting, then every other member that is
/// not hosting and whose `caps` include [`Capabilities::MIGRATION`], in
/// roster order. A member missing from `caps` does not speak migration.
pub fn rank_order(
    roster: &[MemberInfo],
    original: DeviceId,
    caps: &BTreeMap<DeviceId, Capabilities>,
) -> Vec<DeviceId> {
    let speaks_migration = |device: &DeviceId| {
        caps.get(device)
            .is_some_and(|c| c.contains(Capabilities::MIGRATION))
    };
    let mut order: Vec<DeviceId> = roster
        .iter()
        .filter(|m| !m.is_host && m.device_id == original)
        .map(|m| m.device_id)
        .take(1)
        .collect();
    order.extend(
        roster
            .iter()
            .filter(|m| !m.is_host && m.device_id != original && speaks_migration(&m.device_id))
            .map(|m| m.device_id),
    );
    order.truncate(MAX_SUCCESSION_CANDIDATES);
    order
}

/// The remembered set a host hands to its successor in `RoomSuccession`
/// (ADR 0009 §1.10): `inherited` entries first — the original host's own
/// list leads, sorted by id — then `local` additions in id order, capped
/// at [`MAX_INHERITED_REMEMBERED`]. Deterministic: every host derives the
/// same list from the same record and remembered set, and a set grown
/// past the cap keeps the original host's entries.
pub fn cap_remembered(
    inherited: &[WireRememberedDevice],
    local: &BTreeMap<DeviceId, CertFingerprint>,
) -> Vec<WireRememberedDevice> {
    let mut out: Vec<WireRememberedDevice> = inherited.to_vec();
    for (id, cert_fp) in local {
        if !out.iter().any(|r| r.id == *id) {
            out.push(WireRememberedDevice {
                id: *id,
                cert_fp: *cert_fp,
            });
        }
    }
    out.truncate(MAX_INHERITED_REMEMBERED);
    out
}

/// The first candidate of `record` that is online in `roster` and not in
/// `exclude`, or `None` if there is none.
pub fn next_host(
    record: &Succession,
    roster: &[MemberInfo],
    exclude: &BTreeSet<DeviceId>,
) -> Option<DeviceId> {
    record.candidates.iter().copied().find(|candidate| {
        !exclude.contains(candidate) && roster.iter().any(|m| m.device_id == *candidate && m.online)
    })
}

impl Succession {
    /// Checks a record from the wire against `roster`, hosted by `host`
    /// (invariant I8), and returns it if it is consistent:
    ///
    /// - `host` hosts `roster` and is not a candidate;
    /// - the candidates are exactly the rank order this roster gives when
    ///   the candidates are the members that speak migration, so the
    ///   original host comes first whenever it is a member, and no
    ///   candidate is outside the roster or listed twice;
    /// - if the original host is a member, its certificate matches its
    ///   roster entry;
    /// - the remembered devices are within bounds and distinct.
    ///
    /// The sender and the revision are checked by the caller. The
    /// original host's addresses gain the ones its roster entry holds.
    pub fn from_wire(
        wire: &WireSuccession,
        roster: &[MemberInfo],
        host: DeviceId,
    ) -> Option<Succession> {
        if !roster.iter().any(|m| m.device_id == host && m.is_host)
            || wire.candidates.contains(&host)
            || wire.candidates.len() > MAX_SUCCESSION_CANDIDATES
        {
            return None;
        }
        // A member cannot see other members' capabilities, so the wire
        // candidates are taken as the MIGRATION set. This accepts any
        // roster-ordered subset; a host omitting a candidate is
        // uncheckable and only degrades availability (§1.4).
        let caps: BTreeMap<DeviceId, Capabilities> = wire
            .candidates
            .iter()
            .map(|c| (*c, Capabilities::MIGRATION))
            .collect();
        let original = &wire.original_host;
        if rank_order(roster, original.id, &caps) != wire.candidates {
            return None;
        }
        let entry = roster.iter().find(|m| m.device_id == original.id);
        if entry.is_some_and(|m| m.cert_fp != original.cert_fp) {
            return None;
        }
        let mut seen = BTreeSet::new();
        if wire.remembered.len() > MAX_INHERITED_REMEMBERED
            || !wire.remembered.iter().all(|r| seen.insert(r.id))
        {
            return None;
        }
        let known_addrs = entry.map(|m| m.addrs.as_slice()).unwrap_or_default();
        Some(Succession {
            revision: wire.revision,
            original_host: WireDeviceInfo {
                id: original.id,
                cert_fp: original.cert_fp,
                name: sanitize_name_or_default(&original.name, DEFAULT_DEVICE_NAME),
            },
            original_host_addrs: cap_addrs(
                known_addrs.iter().chain(&wire.original_host_addrs),
                MAX_MEMBER_ADDRS,
            ),
            candidates: wire.candidates.clone(),
            remembered: wire.remembered.clone(),
        })
    }

    /// The record as sent on the wire.
    pub fn to_wire(&self) -> WireSuccession {
        WireSuccession {
            revision: self.revision,
            original_host: self.original_host.clone(),
            original_host_addrs: cap_addrs(&self.original_host_addrs, MAX_MEMBER_ADDRS),
            candidates: self
                .candidates
                .iter()
                .copied()
                .take(MAX_SUCCESSION_CANDIDATES)
                .collect(),
            remembered: self
                .remembered
                .iter()
                .take(MAX_INHERITED_REMEMBERED)
                .cloned()
                .collect(),
        }
    }

    /// The place of `device` among the candidates, best first; `None` if
    /// it is not a candidate.
    pub fn rank(&self, device: DeviceId) -> Option<usize> {
        self.candidates.iter().position(|c| *c == device)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::net::{IpAddr, Ipv4Addr};

    use yoink_proto::CertFingerprint;

    use super::*;

    fn id(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    fn addr(n: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, n, 1)), 47100)
    }

    /// Roster entry `n`; `host` marks the host.
    fn member(n: u8, host: bool, online: bool) -> MemberInfo {
        MemberInfo {
            device_id: id(n),
            cert_fp: CertFingerprint([n; 32]),
            name: format!("PC-{n}"),
            display_disambiguator: None,
            is_host: host,
            online,
            addrs: vec![addr(n)],
            monitors: vec![],
            sharing_paused: false,
        }
    }

    fn migration(ns: &[u8]) -> BTreeMap<DeviceId, Capabilities> {
        ns.iter().map(|&n| (id(n), Capabilities(0b11))).collect()
    }

    fn record(original: u8, candidates: &[u8]) -> Succession {
        Succession {
            revision: 7,
            original_host: WireDeviceInfo {
                id: id(original),
                cert_fp: CertFingerprint([original; 32]),
                name: format!("PC-{original}"),
            },
            original_host_addrs: vec![],
            candidates: candidates.iter().map(|&n| id(n)).collect(),
            remembered: vec![],
        }
    }

    #[test]
    fn next_host_follows_rank_order_skips_offline_and_excluded() {
        // Host 1; members 2..=5 in join order, 4 offline.
        let roster = vec![
            member(1, true, true),
            member(2, false, true),
            member(3, false, true),
            member(4, false, false),
            member(5, false, true),
        ];
        let order = rank_order(&roster, id(1), &migration(&[2, 3, 4, 5]));
        assert_eq!(order, vec![id(2), id(3), id(4), id(5)]);
        let rec = record(1, &[2, 3, 4, 5]);
        let none = BTreeSet::new();
        assert_eq!(next_host(&rec, &roster, &none), Some(id(2)));
        assert_eq!(
            next_host(&rec, &roster, &BTreeSet::from([id(2)])),
            Some(id(3))
        );
        // 4 is offline, so the walk goes on to 5.
        assert_eq!(
            next_host(&rec, &roster, &BTreeSet::from([id(2), id(3)])),
            Some(id(5))
        );
        assert_eq!(
            next_host(&rec, &roster, &BTreeSet::from([id(2), id(3), id(5)])),
            None
        );
        // A candidate missing from the roster is never picked.
        let shrunk = vec![member(1, true, true), member(3, false, true)];
        assert_eq!(next_host(&rec, &shrunk, &none), Some(id(3)));
        // Rank is the place in the order.
        assert_eq!(rec.rank(id(2)), Some(0));
        assert_eq!(rec.rank(id(5)), Some(3));
        assert_eq!(rec.rank(id(1)), None);
        assert_eq!(rec.rank(id(9)), None);
        // Members without migration are left out of the order.
        let order = rank_order(&roster, id(1), &migration(&[3, 5]));
        assert_eq!(order, vec![id(3), id(5)]);
        assert_eq!(rank_order(&roster, id(1), &BTreeMap::new()), vec![]);
    }

    #[test]
    fn original_host_ranked_first_wherever_in_roster() {
        let caps = migration(&[1, 3, 4]);
        // 2 hosts; the original host 1 rejoined late, so it sits third.
        let roster = vec![
            member(2, true, true),
            member(3, false, true),
            member(1, false, true),
            member(4, false, true),
        ];
        assert_eq!(rank_order(&roster, id(1), &caps), vec![id(1), id(3), id(4)]);
        // Even without the migration flag recorded for it.
        assert_eq!(
            rank_order(&roster, id(1), &migration(&[3, 4])),
            vec![id(1), id(3), id(4)]
        );
        // Last in the roster: still first.
        let roster = vec![
            member(2, true, true),
            member(3, false, true),
            member(4, false, true),
            member(1, false, true),
        ];
        assert_eq!(rank_order(&roster, id(1), &caps), vec![id(1), id(3), id(4)]);
        // While it hosts it is no candidate at all.
        let roster = vec![
            member(1, true, true),
            member(3, false, true),
            member(4, false, true),
        ];
        assert_eq!(rank_order(&roster, id(1), &caps), vec![id(3), id(4)]);
        // Away from the room: the others keep their join order.
        let roster = vec![
            member(2, true, true),
            member(4, false, true),
            member(3, false, true),
        ];
        assert_eq!(rank_order(&roster, id(1), &caps), vec![id(4), id(3)]);
        // A record built that way is accepted, and one that does not put
        // the original host first is not.
        let roster = vec![
            member(2, true, true),
            member(3, false, true),
            member(1, false, true),
        ];
        assert!(Succession::from_wire(&record(1, &[1, 3]).to_wire(), &roster, id(2)).is_some());
        assert!(Succession::from_wire(&record(1, &[3, 1]).to_wire(), &roster, id(2)).is_none());
        assert!(Succession::from_wire(&record(1, &[3]).to_wire(), &roster, id(2)).is_none());
    }

    #[test]
    fn record_inconsistent_with_roster_rejected() {
        let roster = vec![
            member(1, true, true),
            member(2, false, true),
            member(3, false, false),
            member(4, false, true),
        ];
        let check = |rec: &Succession| Succession::from_wire(&rec.to_wire(), &roster, id(1));

        // Consistent: every subset of members, in roster order.
        for candidates in [&[2u8, 3, 4][..], &[2, 4], &[3], &[]] {
            let rec = record(1, candidates);
            let kept = check(&rec).unwrap();
            assert_eq!(kept.candidates, rec.candidates);
            assert_eq!(kept.revision, 7);
        }
        // The original host's addresses gain the roster's, deduplicated.
        let mut rec = record(1, &[2]);
        rec.original_host_addrs = vec![addr(9), addr(1)];
        let kept = check(&rec).unwrap();
        assert_eq!(kept.original_host_addrs, vec![addr(1), addr(9)]);
        // Its name is sanitised.
        rec.original_host.name = "\u{202E}Desk\n".into();
        assert_eq!(check(&rec).unwrap().original_host.name, "Desk");

        // Out of roster order.
        assert!(check(&record(1, &[4, 2])).is_none());
        // Naming the host.
        assert!(check(&record(1, &[1, 2])).is_none());
        // Naming a device outside the roster.
        assert!(check(&record(1, &[2, 9])).is_none());
        // A duplicate.
        assert!(check(&record(1, &[2, 2])).is_none());
        // The original host's certificate differs from its roster entry.
        let mut rec = record(1, &[2]);
        rec.original_host.cert_fp = CertFingerprint([0xee; 32]);
        assert!(check(&rec).is_none());
        // The claimed host does not host this roster.
        assert!(Succession::from_wire(&record(1, &[2]).to_wire(), &roster, id(2)).is_none());
        assert!(Succession::from_wire(&record(1, &[2]).to_wire(), &roster, id(9)).is_none());
        // Duplicate or too many remembered devices.
        let remembered = |n: u8| WireRememberedDevice {
            id: id(n),
            cert_fp: CertFingerprint([n; 32]),
        };
        let mut wire = record(1, &[2]).to_wire();
        wire.remembered = vec![remembered(5), remembered(6), remembered(5)];
        assert!(Succession::from_wire(&wire, &roster, id(1)).is_none());
        wire.remembered = (0..=MAX_INHERITED_REMEMBERED as u8)
            .map(remembered)
            .collect();
        assert!(Succession::from_wire(&wire, &roster, id(1)).is_none());
        wire.remembered.pop();
        assert_eq!(
            Succession::from_wire(&wire, &roster, id(1))
                .unwrap()
                .remembered
                .len(),
            MAX_INHERITED_REMEMBERED
        );
    }
}
