//! The room's layout state machine (spec 3.5).
//!
//! [`LayoutMachine`] holds the current host-written [`Layout`], the
//! last-reported monitors of every device and the newest display-report
//! generation seen per device. Like [`RoomMachine`](crate::RoomMachine)
//! it is pure and deterministic: no I/O, no clock, and every input
//! answers with [`LayoutAction`]s for the engine to carry out.
//!
//! Only the host writes the layout (decision 1.4): `replace_layout` is
//! the single write path and each accepted change raises `revision` by
//! one and broadcasts one `LayoutSync`. `layout.revision` is the
//! authoritative revision — the machine keeps no private counter — so a
//! member's state is exactly what the last adopted `LayoutSync` carried.
//! Links that name a missing device or monitor stay in the layout and
//! are reported by [`LayoutMachine::broken_links`], healing when the
//! device or monitor returns (spec 1.6).

use std::collections::{BTreeMap, BTreeSet};

use yoink_layout::{DeviceId, DisplayMap, Layout, LinkId, Monitor};
use yoink_proto::DeviceId as ProtoDeviceId;

use crate::layout_wire::proto_device;

/// Something the engine must do on behalf of the layout machine.
#[derive(Debug, Clone, PartialEq)]
pub enum LayoutAction {
    /// Send the whole layout to every member after an accepted change.
    BroadcastLayoutSync {
        /// The new revision.
        revision: u64,
        /// The full new layout.
        layout: Layout,
    },
    /// Relay a first-hand display report to every member so all sides
    /// build the same [`DisplayMap`]. The engine sends a `DisplayReport`
    /// naming `from` to every member, including `from` itself — the echo
    /// is what puts a member's own monitors into its display map.
    RelayDisplays {
        /// The device whose monitors these are.
        from: ProtoDeviceId,
        /// Its monitors.
        monitors: Vec<Monitor>,
    },
    /// Send our own monitors as a `DisplayReport`. `to: None` is the
    /// room's report target: the host when this device is a member; on
    /// the host the engine feeds the report back through
    /// [`LayoutMachine::on_display_report`] so the host's own display map
    /// updates and the report reaches the members as a relay.
    SendDisplayReport {
        /// The peer to report to; `None` is the room's report target.
        to: Option<ProtoDeviceId>,
        /// Our monitors.
        monitors: Vec<Monitor>,
    },
    /// Persist the current layout to `layouts.json`.
    PersistLayout,
}

/// Why [`LayoutMachine::replace_layout`] refused a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LayoutReject {
    /// The caller's `base_revision` is not the current revision: the
    /// layout changed under the edit; the user reapplies on the new one.
    #[error("the layout changed: base revision is stale (current {current})")]
    StaleRevision {
        /// The current revision the caller must rebase on.
        current: u64,
    },
    /// The layout breaks a fatal model rule (`validate` reported an
    /// error that is not a recoverable broken link).
    #[error("the layout breaks a layout rule")]
    InvalidLayout,
}

/// The layout state machine. Holds no role flag: the engine calls the
/// host-side methods (`replace_layout`, `restore_persisted`) only while
/// hosting, and `on_layout_sync` only as a member.
pub struct LayoutMachine {
    /// The current layout; `layout.revision` is the revision.
    layout: Layout,
    /// The last-reported monitors of every device, keyed by device.
    displays: DisplayMap,
    /// The newest display-report generation seen per device.
    generations: BTreeMap<DeviceId, u64>,
    /// Member: the host changed and the next `LayoutSync` is accepted
    /// whatever its revision — revisions order writes within one host's
    /// reign and are never compared across hosts (ADR 0009 §1.8).
    accept_next_sync: bool,
}

impl Default for LayoutMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl LayoutMachine {
    /// An empty machine: revision 0, no displays.
    pub fn new() -> Self {
        Self {
            layout: Layout::default(),
            displays: DisplayMap::new(),
            generations: BTreeMap::new(),
            accept_next_sync: false,
        }
    }

    /// Host: adopts a restored persisted layout at revision 1 (decision
    /// 1.5: a fresh room starts a fresh history, and members learn the
    /// layout only through `LayoutSync`). Links and positions are kept
    /// as stored; links stay broken until their devices report displays.
    /// Returns no actions — nothing is on the wire yet.
    pub fn restore_persisted(&mut self, layout: Layout) -> Vec<LayoutAction> {
        let mut restored = layout;
        restored.revision = 1;
        self.layout = restored;
        Vec::new()
    }

    /// The current layout.
    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The current revision: `layout.revision`, the wire value.
    pub fn revision(&self) -> u64 {
        self.layout.revision
    }

    /// The monitors every device last reported.
    pub fn displays(&self) -> &DisplayMap {
        &self.displays
    }

    /// The links currently broken: an end names a device or monitor
    /// missing from the display map. Deterministic — every device
    /// computes the same set from the same data.
    pub fn broken_links(&self) -> BTreeSet<LinkId> {
        yoink_layout::broken_links(&self.layout, &self.displays)
    }

    /// Both sides: this device's own monitors changed. Asks the engine
    /// to report them; the machine's own display-map entry updates when
    /// the report comes back through [`Self::on_display_report`] (on the
    /// host directly, on a member via the host's relayed echo).
    pub fn on_local_displays(&mut self, monitors: Vec<Monitor>) -> Vec<LayoutAction> {
        vec![LayoutAction::SendDisplayReport { to: None, monitors }]
    }

    /// A `DisplayReport` arrived: `sender` is the authenticated peer,
    /// `device` is whose monitors are reported. The engine validates
    /// direction: member→host reports always have `device == sender`,
    /// and on the member side `sender` is the host.
    ///
    /// A report whose `generation` is not newer than the last one seen
    /// for `device` is ignored — generations are tracked per reported
    /// device. An accepted report updates the display map; a first-hand
    /// report (`sender == device`) is relayed to the members, and the
    /// first report for a device with no position places it with
    /// [`yoink_layout::suggest_position`], raises the revision and
    /// broadcasts. Auto-placement is deterministic, so a member that
    /// sees a relay before the matching `LayoutSync` computes the same
    /// position the host did.
    pub fn on_display_report(
        &mut self,
        sender: DeviceId,
        device: DeviceId,
        generation: u64,
        monitors: Vec<Monitor>,
    ) -> Vec<LayoutAction> {
        let stale = self
            .generations
            .get(&device)
            .is_some_and(|seen| generation <= *seen);
        if stale {
            return Vec::new();
        }
        self.generations.insert(device, generation);
        self.displays.set(device, monitors.clone());
        let mut actions = Vec::new();
        let mut placed = false;
        if !self.layout.positions.contains_key(&device) {
            let point = yoink_layout::suggest_position(&self.layout.positions);
            self.layout.positions.insert(device, point);
            self.layout.revision = self.layout.revision.saturating_add(1);
            placed = true;
            actions.push(LayoutAction::BroadcastLayoutSync {
                revision: self.layout.revision,
                layout: self.layout.clone(),
            });
        }
        if sender == device {
            actions.push(LayoutAction::RelayDisplays {
                from: proto_device(device),
                monitors,
            });
        }
        if placed {
            actions.push(LayoutAction::PersistLayout);
        }
        actions
    }

    /// Host: `device` went offline. Its displays and links stay (spec
    /// 1.6: kept, shown greyed) so its links keep working on return.
    /// Its recorded report generation is dropped: a returning member's
    /// engine restarts its report counter, and keeping the old high
    /// watermark would silence every fresh report.
    pub fn on_member_offline(&mut self, device: DeviceId) {
        self.generations.remove(&device);
    }

    /// Every known display report as `(device, generation, monitors)` —
    /// the catch-up a host sends to a member coming online so its
    /// display map matches the room's. A device whose generation was
    /// dropped (it is offline) is replayed at generation 0: its next
    /// first-hand report always wins.
    pub fn display_reports(&self) -> Vec<(ProtoDeviceId, u64, Vec<Monitor>)> {
        self.displays
            .iter()
            .map(|(device, monitors)| {
                let generation = self.generations.get(device).copied().unwrap_or(0);
                (proto_device(*device), generation, monitors.to_vec())
            })
            .collect()
    }

    /// Member: the room's host changed (succession or merge, ADR 0009).
    /// The next `LayoutSync` is accepted whatever its revision, then the
    /// strictly-increasing rule applies again.
    pub fn on_host_changed(&mut self) {
        self.accept_next_sync = true;
    }

    /// Member: the host sent a `LayoutSync`, a full replacement. Ignored
    /// unless `layout.revision` strictly increases; the wire revision is
    /// authoritative, so there is no private counter to drift. After a
    /// host change the next sync wins at any revision (ADR 0009 §1.8).
    /// Returns no actions.
    pub fn on_layout_sync(&mut self, layout: Layout) -> Vec<LayoutAction> {
        if !self.accept_next_sync && layout.revision <= self.layout.revision {
            return Vec::new();
        }
        self.accept_next_sync = false;
        self.layout = layout;
        Vec::new()
    }

    /// Host: the only write path. `base_revision` must be the current
    /// revision and the layout must pass [`yoink_layout::validate`];
    /// recoverable broken links (`MissingDevice`/`MissingMonitor`) are
    /// allowed through and kept. On accept the caller's
    /// `layout.revision` is meaningless: the stored revision becomes
    /// `base_revision + 1` and one `LayoutSync` broadcast is emitted.
    ///
    /// # Errors
    ///
    /// [`LayoutReject::StaleRevision`] when `base_revision` differs from
    /// the current revision; [`LayoutReject::InvalidLayout`] on a fatal
    /// validation error.
    pub fn replace_layout(
        &mut self,
        base_revision: u64,
        mut layout: Layout,
    ) -> Result<Vec<LayoutAction>, LayoutReject> {
        if base_revision != self.layout.revision {
            return Err(LayoutReject::StaleRevision {
                current: self.layout.revision,
            });
        }
        let issues = yoink_layout::validate(&layout, &self.displays);
        if !yoink_layout::is_valid(&issues) {
            return Err(LayoutReject::InvalidLayout);
        }
        layout.revision = base_revision.saturating_add(1);
        self.layout = layout;
        Ok(vec![
            LayoutAction::BroadcastLayoutSync {
                revision: self.layout.revision,
                layout: self.layout.clone(),
            },
            LayoutAction::PersistLayout,
        ])
    }

    /// Leaving a room resets everything: layout, displays, generations.
    pub fn reset(&mut self) {
        self.layout = Layout::default();
        self.displays = DisplayMap::new();
        self.generations.clear();
        self.accept_next_sync = false;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::collections::BTreeMap;
    use yoink_layout::{
        AUTO_PLACE_GAP, DiagramPoint, Direction, EdgeRef, Link, MonitorId, PxRect, Side, Span,
    };

    /// A device id filled with one byte value.
    fn device(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    /// The same id in `yoink_proto` form.
    fn proto(n: u8) -> ProtoDeviceId {
        ProtoDeviceId([n; 32])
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

    fn link(id: u64, a: EdgeRef, b: EdgeRef) -> Link {
        Link {
            id: LinkId(id),
            a,
            b,
            direction: Direction::Both,
        }
    }

    /// A draft layout for `replace_layout`; the revision field is
    /// meaningless to the machine.
    fn draft(links: Vec<Link>) -> Layout {
        Layout {
            revision: 999,
            links,
            positions: BTreeMap::new(),
        }
    }

    /// The broadcast actions in `actions`.
    fn broadcasts(actions: &[LayoutAction]) -> Vec<&LayoutAction> {
        actions
            .iter()
            .filter(|a| matches!(a, LayoutAction::BroadcastLayoutSync { .. }))
            .collect()
    }

    #[test]
    fn display_report_newer_generation_replaces_older_ignored() {
        let mut machine = LayoutMachine::new();
        let a = monitor("a", 0, 0, 1920, 1080);
        let b = monitor("b", 1920, 0, 3840, 1080);
        let z = monitor("z", 0, 0, 1, 1);

        machine.on_display_report(device(2), device(2), 5, vec![a.clone()]);
        assert_eq!(
            machine.displays().get(&device(2)),
            Some([a.clone()].as_slice())
        );

        // A newer generation replaces the stored monitors and relays;
        // the device already has a position, so nothing broadcasts.
        let actions = machine.on_display_report(device(2), device(2), 7, vec![a.clone(), b]);
        assert!(broadcasts(&actions).is_empty());
        assert!(
            actions.iter().any(
                |a| matches!(a, LayoutAction::RelayDisplays { from, .. } if *from == proto(2))
            ),
            "{actions:?}"
        );
        assert_eq!(machine.displays().get(&device(2)).unwrap().len(), 2);

        // Older or equal generations are ignored entirely: no map
        // change, no actions.
        for generation in [6, 7] {
            let actions =
                machine.on_display_report(device(2), device(2), generation, vec![z.clone()]);
            assert_eq!(actions, Vec::new(), "generation {generation}");
            assert_eq!(machine.displays().get(&device(2)).unwrap().len(), 2);
        }

        // Generations are tracked per device: another device's counter
        // starts wherever it likes.
        machine.on_display_report(device(3), device(3), 1, vec![z]);
        assert_eq!(machine.displays().get(&device(3)).unwrap().len(), 1);
    }

    #[test]
    fn first_report_auto_places_and_broadcasts_new_revision() {
        let mut machine = LayoutMachine::new();
        assert_eq!(machine.revision(), 0);
        let m1 = monitor("m1", 0, 0, 1920, 1080);

        // The first report for a device with no position places it at
        // the origin (empty map), bumps the revision and broadcasts.
        let actions = machine.on_display_report(device(2), device(2), 1, vec![m1.clone()]);
        assert_eq!(machine.revision(), 1);
        assert_eq!(
            machine.layout().positions[&device(2)],
            DiagramPoint { x: 0.0, y: 0.0 }
        );
        let [broadcast, relay, persist] = &actions[..] else {
            panic!("expected broadcast + relay + persist, got {actions:?}");
        };
        assert!(
            matches!(broadcast, LayoutAction::BroadcastLayoutSync { revision: 1, layout } if layout == machine.layout())
        );
        assert!(
            matches!(relay, LayoutAction::RelayDisplays { from, monitors } if *from == proto(2) && *monitors == vec![m1.clone()])
        );
        assert_eq!(persist, &LayoutAction::PersistLayout);

        // The next new device is placed right of the rightmost node.
        let actions = machine.on_display_report(device(3), device(3), 1, vec![m1.clone()]);
        assert_eq!(machine.revision(), 2);
        assert_eq!(
            machine.layout().positions[&device(3)],
            DiagramPoint {
                x: AUTO_PLACE_GAP,
                y: 0.0,
            }
        );
        assert_eq!(broadcasts(&actions).len(), 1);

        // A newer report for a device that already has a position
        // relays but does not re-place or bump the revision.
        let actions = machine.on_display_report(device(2), device(2), 2, vec![m1]);
        assert_eq!(machine.revision(), 2);
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], LayoutAction::RelayDisplays { .. }));
    }

    #[test]
    fn replace_layout_stale_revision_rejected() {
        let mut machine = LayoutMachine::new();
        // First report bumps the revision to 1.
        machine.on_display_report(device(1), device(1), 1, vec![monitor("m", 0, 0, 1, 1)]);

        for base in [0, 2, 9] {
            assert_eq!(
                machine.replace_layout(base, draft(Vec::new())),
                Err(LayoutReject::StaleRevision { current: 1 }),
                "base {base}"
            );
        }
        // Nothing changed while rejecting.
        assert_eq!(machine.revision(), 1);
        // The current revision is the accepted base.
        assert!(machine.replace_layout(1, draft(Vec::new())).is_ok());
    }

    #[test]
    fn replace_layout_fatal_errors_rejected_broken_allowed() {
        let mut machine = LayoutMachine::new();
        machine.on_display_report(
            device(1),
            device(1),
            1,
            vec![monitor("m1", 0, 0, 1000, 800)],
        );
        machine.on_display_report(
            device(2),
            device(2),
            1,
            vec![monitor("m1", 0, 0, 1000, 800)],
        );
        assert_eq!(machine.revision(), 2);

        // Fatal: a link joining a device to itself.
        let self_link = draft(vec![link(
            1,
            edge(1, "m1", Side::Right),
            edge(1, "m1", Side::Left),
        )]);
        assert_eq!(
            machine.replace_layout(2, self_link),
            Err(LayoutReject::InvalidLayout)
        );

        // Fatal: two links sharing an id.
        let dupe = draft(vec![
            link(3, edge(1, "m1", Side::Right), edge(2, "m1", Side::Left)),
            link(3, edge(1, "m1", Side::Left), edge(2, "m1", Side::Right)),
        ]);
        assert_eq!(
            machine.replace_layout(2, dupe),
            Err(LayoutReject::InvalidLayout)
        );

        // No longer fatal: ends on non-opposite sides. The linear
        // editor lets the host pair any edge with any edge.
        let any_sides = draft(vec![link(
            2,
            edge(1, "m1", Side::Right),
            edge(2, "m1", Side::Right),
        )]);
        assert!(machine.replace_layout(2, any_sides).is_ok());
        assert_eq!(machine.revision(), 3);

        // Broken-but-allowed: a link naming a device that never
        // reported stays in the layout and shows as broken.
        let missing = draft(vec![link(
            4,
            edge(1, "m1", Side::Right),
            edge(9, "ghost", Side::Left),
        )]);
        let actions = machine.replace_layout(3, missing).unwrap();
        assert_eq!(machine.revision(), 4);
        assert_eq!(machine.layout().links[0].id, LinkId(4));
        assert!(machine.broken_links().contains(&LinkId(4)));
        assert!(!actions.is_empty());
    }

    #[test]
    fn accepted_change_increments_revision_and_broadcasts_once() {
        let mut machine = LayoutMachine::new();
        machine.on_display_report(
            device(1),
            device(1),
            1,
            vec![monitor("m1", 0, 0, 1000, 800)],
        );
        machine.on_display_report(
            device(2),
            device(2),
            1,
            vec![monitor("m1", 0, 0, 1000, 800)],
        );

        let good = draft(vec![link(
            1,
            edge(1, "m1", Side::Right),
            edge(2, "m1", Side::Left),
        )]);
        let actions = machine.replace_layout(2, good).unwrap();
        // The caller's revision (999 in the draft) is overwritten with
        // base + 1, and exactly one broadcast plus a persist are emitted.
        assert_eq!(machine.revision(), 3);
        assert_eq!(machine.layout().revision, 3);
        let [broadcast, persist] = &actions[..] else {
            panic!("expected broadcast + persist, got {actions:?}");
        };
        assert!(
            matches!(broadcast, LayoutAction::BroadcastLayoutSync { revision: 3, layout } if layout == machine.layout())
        );
        assert_eq!(persist, &LayoutAction::PersistLayout);
        // The accepted link is not broken: both devices reported.
        assert!(machine.broken_links().is_empty());
    }

    #[test]
    fn member_ignores_older_or_equal_layout_sync() {
        let mut machine = LayoutMachine::new();
        let mut positions = BTreeMap::new();
        positions.insert(device(1), DiagramPoint { x: 5.0, y: 6.0 });
        let adopted = Layout {
            revision: 5,
            links: Vec::new(),
            positions,
        };
        machine.on_layout_sync(adopted.clone());
        assert_eq!(machine.revision(), 5);

        // Equal and older revisions change nothing and emit nothing.
        let same = Layout {
            revision: 5,
            links: vec![link(
                1,
                edge(1, "m1", Side::Right),
                edge(2, "m1", Side::Left),
            )],
            positions: BTreeMap::new(),
        };
        assert_eq!(machine.on_layout_sync(same), Vec::new());
        assert_eq!(machine.on_layout_sync(adopted.clone()), Vec::new());
        let older = Layout {
            revision: 3,
            links: Vec::new(),
            positions: BTreeMap::new(),
        };
        assert_eq!(machine.on_layout_sync(older), Vec::new());
        assert_eq!(machine.layout(), &adopted);
        assert_eq!(machine.revision(), 5);

        // Revision 0 does not adopt onto a fresh machine either.
        let mut fresh = LayoutMachine::new();
        assert_eq!(fresh.on_layout_sync(Layout::default()), Vec::new());
        assert_eq!(fresh.revision(), 0);
    }

    #[test]
    fn member_adopts_newer_layout_sync() {
        let mut machine = LayoutMachine::new();
        machine.on_display_report(
            device(1),
            device(1),
            1,
            vec![monitor("m1", 0, 0, 1000, 800)],
        );
        machine.on_display_report(
            device(2),
            device(2),
            1,
            vec![monitor("m1", 0, 0, 1000, 800)],
        );
        assert_eq!(machine.revision(), 2);

        let mut positions = BTreeMap::new();
        positions.insert(device(1), DiagramPoint { x: 0.0, y: 0.0 });
        positions.insert(device(2), DiagramPoint { x: 40.0, y: 0.0 });
        let sync = Layout {
            revision: 4,
            links: vec![link(
                1,
                edge(1, "m1", Side::Right),
                edge(2, "m1", Side::Left),
            )],
            positions,
        };
        assert_eq!(machine.on_layout_sync(sync.clone()), Vec::new());
        assert_eq!(machine.layout(), &sync);
        assert_eq!(machine.revision(), 4);
        // The display map is untouched: broken links compute empty.
        assert!(machine.broken_links().is_empty());
    }

    #[test]
    fn host_change_accepts_next_sync_at_any_revision() {
        // A member at revision 5 that retargets to a new host adopts
        // that host's layout even at a lower revision: revisions order
        // writes within one reign only (ADR 0009 §1.8).
        let mut machine = LayoutMachine::new();
        let mut positions = BTreeMap::new();
        positions.insert(device(1), DiagramPoint { x: 5.0, y: 6.0 });
        machine.on_layout_sync(Layout {
            revision: 5,
            links: Vec::new(),
            positions,
        });
        assert_eq!(machine.revision(), 5);

        // Without a host change the stale check still holds.
        let stale = Layout {
            revision: 2,
            links: Vec::new(),
            positions: BTreeMap::new(),
        };
        assert_eq!(machine.on_layout_sync(stale.clone()), Vec::new());
        assert_eq!(machine.revision(), 5);

        // After it, the next sync wins at any revision — only the next.
        machine.on_host_changed();
        let other = Layout {
            revision: 2,
            links: vec![link(
                1,
                edge(2, "m1", Side::Right),
                edge(3, "m1", Side::Left),
            )],
            positions: BTreeMap::new(),
        };
        assert_eq!(machine.on_layout_sync(other.clone()), Vec::new());
        assert_eq!(machine.layout(), &other);
        assert_eq!(machine.on_layout_sync(stale), Vec::new());
        assert_eq!(machine.layout(), &other);
    }

    #[test]
    fn offline_member_keeps_links_and_displays() {
        let mut machine = LayoutMachine::new();
        machine.on_display_report(
            device(1),
            device(1),
            1,
            vec![monitor("m1", 0, 0, 1000, 800)],
        );
        machine.on_display_report(
            device(2),
            device(2),
            7,
            vec![monitor("m1", 0, 0, 1000, 800)],
        );
        machine
            .replace_layout(
                2,
                draft(vec![link(
                    1,
                    edge(1, "m1", Side::Right),
                    edge(2, "m1", Side::Left),
                )]),
            )
            .unwrap();
        assert_eq!(machine.revision(), 3);

        machine.on_member_offline(device(2));
        // Displays and links are kept; nothing turns broken.
        assert!(machine.displays().get(&device(2)).is_some());
        assert!(machine.broken_links().is_empty());
        assert_eq!(machine.revision(), 3);

        // Its generation is forgotten: when it returns with a counter
        // restarted at 1, the report is accepted, not taken for stale.
        let fresh = monitor("m1", 0, 0, 2560, 1440);
        let actions = machine.on_display_report(device(2), device(2), 1, vec![fresh.clone()]);
        assert_eq!(machine.displays().get(&device(2)), Some([fresh].as_slice()));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, LayoutAction::RelayDisplays { .. }))
        );
        assert!(machine.broken_links().is_empty());
    }

    #[test]
    fn monitor_removed_marks_link_broken_restored_on_return() {
        let mut machine = LayoutMachine::new();
        machine.on_display_report(
            device(1),
            device(1),
            1,
            vec![monitor("m1", 0, 0, 1000, 800)],
        );
        machine.on_display_report(
            device(2),
            device(2),
            1,
            vec![monitor("m1", 0, 0, 1000, 800)],
        );
        machine
            .replace_layout(
                2,
                draft(vec![link(
                    1,
                    edge(1, "m1", Side::Right),
                    edge(2, "m1", Side::Left),
                )]),
            )
            .unwrap();
        assert!(machine.broken_links().is_empty());

        // The member's monitor disappears: the link is kept but broken.
        machine.on_display_report(device(2), device(2), 2, vec![monitor("m2", 0, 0, 800, 600)]);
        assert_eq!(machine.broken_links(), BTreeSet::from([LinkId(1)]));
        assert_eq!(machine.layout().links.len(), 1);

        // It returns (the stable id is back): the link works again.
        machine.on_display_report(
            device(2),
            device(2),
            3,
            vec![monitor("m1", 0, 0, 2560, 1440)],
        );
        assert!(machine.broken_links().is_empty());
    }

    #[test]
    fn reset_clears_everything() {
        let mut machine = LayoutMachine::new();
        machine.on_display_report(device(1), device(1), 1, vec![monitor("m1", 0, 0, 1, 1)]);
        machine.reset();
        assert_eq!(machine.revision(), 0);
        assert_eq!(machine.layout(), &Layout::default());
        assert!(machine.displays().iter().next().is_none());
        assert!(machine.broken_links().is_empty());
        // A device may report at its low generation again after reset.
        let actions = machine.on_display_report(device(1), device(1), 1, vec![]);
        assert!(!actions.is_empty());
        assert_eq!(machine.revision(), 1);
    }

    #[test]
    fn restore_persisted_adopts_at_revision_one() {
        let mut machine = LayoutMachine::new();
        let mut positions = BTreeMap::new();
        positions.insert(device(4), DiagramPoint { x: 12.0, y: 3.0 });
        let persisted = Layout {
            revision: 41,
            links: vec![link(
                2,
                edge(4, "m1", Side::Right),
                edge(5, "m1", Side::Left),
            )],
            positions,
        };
        assert_eq!(machine.restore_persisted(persisted.clone()), Vec::new());
        // Revision restarts at 1; links and positions survive.
        assert_eq!(machine.revision(), 1);
        assert_eq!(machine.layout().links, persisted.links);
        assert_eq!(machine.layout().positions, persisted.positions);
        // With no displays yet the stored link is broken, not dropped.
        assert_eq!(machine.broken_links(), BTreeSet::from([LinkId(2)]));
    }

    #[test]
    fn local_displays_asks_engine_to_report() {
        let mut machine = LayoutMachine::new();
        let monitors = vec![monitor("m1", 0, 0, 1920, 1080)];
        assert_eq!(
            machine.on_local_displays(monitors.clone()),
            vec![LayoutAction::SendDisplayReport { to: None, monitors }]
        );
    }
}
