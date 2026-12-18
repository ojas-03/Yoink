//! A deterministic simulated network for multi-device tests: a FIFO packet
//! switch plus a link table that tests can cut, partition and heal.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;

use yoink_proto::{ControlMessage, DeviceId};

/// One control message in flight.
#[derive(Debug, Clone)]
pub struct SimPacket {
    /// The sender.
    pub from: DeviceId,
    /// The receiver.
    pub to: DeviceId,
    /// The message.
    pub msg: ControlMessage,
}

/// A deterministic packet switch: packets are delivered in the order they
/// were queued, and only while the link between the two nodes is up.
#[derive(Debug, Default)]
pub struct SimNetwork {
    /// Registered nodes and the addresses they are reachable at.
    nodes: BTreeMap<DeviceId, Vec<SocketAddr>>,
    /// Links cut by [`SimNetwork::drop_link`], stored as (lower, higher).
    cut_links: BTreeSet<(DeviceId, DeviceId)>,
    /// Nodes cut off from every other node.
    partitioned: BTreeSet<DeviceId>,
    /// Packets in flight, oldest first.
    queue: VecDeque<SimPacket>,
}

/// The order-independent key of the link between `a` and `b`.
fn link(a: DeviceId, b: DeviceId) -> (DeviceId, DeviceId) {
    if a <= b { (a, b) } else { (b, a) }
}

impl SimNetwork {
    /// An empty network.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a node, or replaces the addresses of a known one.
    pub fn register_node(&mut self, id: DeviceId, addrs: Vec<SocketAddr>) {
        self.nodes.insert(id, addrs);
    }

    /// The addresses a node is reachable at; empty for an unknown node.
    pub fn addrs(&self, id: DeviceId) -> Vec<SocketAddr> {
        self.nodes.get(&id).cloned().unwrap_or_default()
    }

    /// Gives a known node new addresses, as after a network change.
    pub fn rebind_addrs(&mut self, id: DeviceId, new_addrs: Vec<SocketAddr>) {
        if let Some(addrs) = self.nodes.get_mut(&id) {
            *addrs = new_addrs;
        }
    }

    /// Cuts the link between `a` and `b`, in both directions.
    pub fn drop_link(&mut self, a: DeviceId, b: DeviceId) {
        self.cut_links.insert(link(a, b));
    }

    /// Restores a link cut by [`SimNetwork::drop_link`].
    pub fn restore_link(&mut self, a: DeviceId, b: DeviceId) {
        self.cut_links.remove(&link(a, b));
    }

    /// Cuts every link of `id`, as when the device sleeps or loses its
    /// network.
    pub fn partition(&mut self, id: DeviceId) {
        self.partitioned.insert(id);
    }

    /// Ends a partition. Links cut one by one stay cut.
    pub fn heal_partition(&mut self, id: DeviceId) {
        self.partitioned.remove(&id);
    }

    /// Whether `a` and `b` can currently exchange packets.
    pub fn is_linked(&self, a: DeviceId, b: DeviceId) -> bool {
        self.nodes.contains_key(&a)
            && self.nodes.contains_key(&b)
            && !self.partitioned.contains(&a)
            && !self.partitioned.contains(&b)
            && !self.cut_links.contains(&link(a, b))
    }

    /// Queues a packet. Returns `false`, dropping it, when the link is
    /// down or a node is unknown.
    pub fn enqueue(&mut self, from: DeviceId, to: DeviceId, msg: ControlMessage) -> bool {
        if !self.is_linked(from, to) {
            return false;
        }
        self.queue.push_back(SimPacket { from, to, msg });
        true
    }

    /// The oldest deliverable packet. Packets whose link went down after
    /// they were queued are dropped.
    pub fn drain_next(&mut self) -> Option<SimPacket> {
        while let Some(packet) = self.queue.pop_front() {
            if self.is_linked(packet.from, packet.to) {
                return Some(packet);
            }
        }
        None
    }

    /// Packets still queued, including ones that will be dropped.
    pub fn pending(&self) -> usize {
        self.queue.len()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn id(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    fn addr(n: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, n)), 47100)
    }

    fn ping(seq: u64) -> ControlMessage {
        ControlMessage::Ping { seq }
    }

    fn net3() -> SimNetwork {
        let mut net = SimNetwork::new();
        for n in 1..=3 {
            net.register_node(id(n), vec![addr(n)]);
        }
        net
    }

    fn drain_all(net: &mut SimNetwork) -> Vec<(u8, u8, ControlMessage)> {
        std::iter::from_fn(|| net.drain_next())
            .map(|p| (p.from.0[0], p.to.0[0], p.msg))
            .collect()
    }

    #[test]
    fn sim_network_delivers_in_order_and_drops_on_cut_links() {
        let mut net = net3();
        assert_eq!(net.addrs(id(2)), vec![addr(2)]);
        assert!(net.addrs(id(9)).is_empty());
        net.rebind_addrs(id(2), vec![addr(20), addr(21)]);
        assert_eq!(net.addrs(id(2)), vec![addr(20), addr(21)]);

        assert!(net.enqueue(id(1), id(2), ping(1)));
        assert!(net.enqueue(id(1), id(2), ping(2)));
        assert!(net.enqueue(id(2), id(3), ping(3)));
        assert_eq!(net.pending(), 3);
        assert_eq!(
            drain_all(&mut net),
            vec![(1, 2, ping(1)), (1, 2, ping(2)), (2, 3, ping(3))]
        );
        assert_eq!(net.pending(), 0);
        assert!(net.drain_next().is_none());

        // An unknown node can neither send nor receive.
        assert!(!net.enqueue(id(1), id(9), ping(4)));
        assert!(!net.enqueue(id(9), id(1), ping(4)));
        assert!(!net.is_linked(id(1), id(9)));

        // A packet queued before the cut is dropped at drain time.
        assert!(net.enqueue(id(1), id(2), ping(5)));
        assert!(net.enqueue(id(1), id(3), ping(6)));
        net.drop_link(id(2), id(1));
        assert!(!net.is_linked(id(1), id(2)));
        assert!(!net.is_linked(id(2), id(1)));
        assert!(net.is_linked(id(1), id(3)));
        assert!(!net.enqueue(id(2), id(1), ping(7)));
        assert_eq!(drain_all(&mut net), vec![(1, 3, ping(6))]);

        net.restore_link(id(1), id(2));
        assert!(net.is_linked(id(2), id(1)));
        assert!(net.enqueue(id(2), id(1), ping(8)));
        assert_eq!(drain_all(&mut net), vec![(2, 1, ping(8))]);
    }

    #[test]
    fn partition_and_heal_affect_all_links_of_a_node() {
        let mut net = net3();
        assert!(net.enqueue(id(1), id(2), ping(1)));
        assert!(net.enqueue(id(2), id(3), ping(2)));
        assert!(net.enqueue(id(3), id(1), ping(3)));
        net.partition(id(1));
        assert!(!net.is_linked(id(1), id(2)));
        assert!(!net.is_linked(id(3), id(1)));
        assert!(net.is_linked(id(2), id(3)));
        assert!(!net.enqueue(id(2), id(1), ping(4)));
        assert_eq!(drain_all(&mut net), vec![(2, 3, ping(2))]);

        // Healing restores the node's links but not a separately cut one.
        net.drop_link(id(1), id(3));
        net.heal_partition(id(1));
        assert!(net.is_linked(id(1), id(2)));
        assert!(!net.is_linked(id(1), id(3)));
        net.restore_link(id(3), id(1));
        assert!(net.is_linked(id(1), id(3)));
        assert!(net.enqueue(id(1), id(3), ping(5)));
        assert_eq!(drain_all(&mut net), vec![(1, 3, ping(5))]);
    }
}
