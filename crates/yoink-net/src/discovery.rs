//! Discovery: advertising and browsing rooms over mDNS, sanitising the
//! untrusted TXT record fields before display, and joining by address
//! where mDNS is blocked.
//!
//! Every value received over mDNS (TXT keys and values, instance names,
//! member counts, addresses) is an untrusted hint (invariant I8): it is
//! bounded and sanitised by [`DiscoveryTable`] before anything else sees
//! it, and malformed records are ignored, never a panic.
//!
//! # Liveness
//!
//! mdns-sd does not report a healthy service again once it is resolved:
//! TTL refreshes are silent. So the advertiser uses the crate's minimum
//! TTL ([`ADVERTISED_TTL_SECS`]) and [`MdnsBrowser`] runs a pump thread that
//! every [`BROWSE_REFRESH_INTERVAL`]:
//!
//! 1. calls `browse_cache`, which re-emits `ServiceResolved` for every live
//!    cached instance without network traffic, refreshing `last_seen`;
//! 2. calls `verify` for every known instance, which re-queries its SRV and
//!    address records and, if nothing answers within [`VERIFY_TIMEOUT`],
//!    flushes them so the daemon emits `ServiceRemoved`;
//! 3. prunes entries not seen for [`DISCOVERY_EXPIRY_MS`] as a backstop.
//!
//! In mdns-sd 0.22.1, `browse_cache` (like `browse`) *replaces* the
//! daemon's single event sender for the service type with a new channel
//! and cancels the pending browse retransmissions. All later events,
//! including `ServiceRemoved`, arrive on the receiver it returns, so the
//! pump switches to that receiver and drains the previous one until the
//! next swap. Because the swap also cancels the network re-query schedule,
//! every [`NETWORK_REQUERY_EVERY_TICKS`]th tick uses `browse` instead, so a
//! host whose announcement was lost is still found.

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mdns_sd::{Receiver, RecvTimeoutError, ServiceDaemon, ServiceEvent, ServiceInfo, TryRecvError};
use yoink_platform::Clock;
use yoink_proto::{
    DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME, MAX_MEMBER_ADDRS, MAX_ROOM_DEVICES, RoomId,
    sanitize_name, sanitize_name_or_default,
};

/// The DNS-SD service type a Yoink host advertises (spec 3.6).
pub const MDNS_SERVICE_TYPE: &str = "_yoink._udp.local.";

/// A room not seen for longer than this is dropped. Covers one missed
/// [`BROWSE_REFRESH_INTERVAL`] refresh plus scheduling slack, and keeps a
/// vanished host on screen for under ten seconds.
pub const DISCOVERY_EXPIRY_MS: u64 = 9_000;

/// Most advertised instances kept at once. Far more than a home or office
/// network has, and a bound on memory if something floods the LAN with
/// fake advertisements; the least recently seen entry is evicted.
pub const MAX_DISCOVERED_ROOMS: usize = 64;

/// How often the browser refreshes the cache, verifies known hosts and
/// prunes expired entries. Below half of [`DISCOVERY_EXPIRY_MS`] so a live
/// room is refreshed at least twice before it could expire.
pub const BROWSE_REFRESH_INTERVAL: Duration = Duration::from_secs(4);

/// How long a host has to answer a `verify` query before mdns-sd flushes
/// its records. With the 4 s tick a dead host is gone within about 9 s.
pub const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);

/// Every this many ticks the browser re-queries the network instead of
/// only reading its cache, so a missed announcement is recovered within
/// about half a minute without sending a query every tick.
pub const NETWORK_REQUERY_EVERY_TICKS: u32 = 8;

/// TTL, in seconds, of every record the advertiser publishes: the mdns-sd
/// minimum, so browsers refresh often and a crashed host's records age
/// out quickly.
pub const ADVERTISED_TTL_SECS: u32 = ServiceInfo::MIN_TTL;

/// TXT key: protocol major version, decimal.
const KEY_VERSION: &str = "v";
/// TXT key: room id, 32 hex characters.
const KEY_ROOM_ID: &str = "rid";
/// TXT key: room name.
const KEY_ROOM_NAME: &str = "rn";
/// TXT key: host device name.
const KEY_HOST_NAME: &str = "hn";
/// TXT key: member count, decimal.
const KEY_MEMBER_COUNT: &str = "mc";
/// TXT key: host certificate fingerprint prefix, 8 lowercase hex chars.
const KEY_FP_PREFIX: &str = "fp";

/// Longest DNS name, in bytes (RFC 1035). Longer instance names are not
/// real mDNS names and are ignored.
const MAX_FULLNAME_BYTES: usize = 255;

/// Most TXT properties looked at in one record. Ours has six; the rest of
/// a padded record is ignored rather than scanned.
const MAX_TXT_PROPS: usize = 32;

/// Longest TXT string on the wire (one length byte, RFC 6763 6.1). Raw
/// values are cut to this before sanitising.
const MAX_TXT_STRING_BYTES: usize = 255;

/// Byte budget for an advertised name value: a TXT string holds 255 bytes
/// including the key and `=`, and 64 four-byte characters would not fit.
const MAX_ADVERTISED_NAME_BYTES: usize = 200;

/// Length of the fingerprint prefix carried in the `fp` key.
const FP_PREFIX_HEX_CHARS: usize = 8;

/// Most characters of a join address accepted: the longest bracketed
/// IPv6 address with a port is 47 characters, so this leaves ample room.
const MAX_JOIN_INPUT_CHARS: usize = 100;

/// Most characters of the user's input echoed back in an error.
const MAX_ECHO_CHARS: usize = 64;

/// Longest DNS label, in bytes, for the advertised instance and host name.
const MAX_LABEL_BYTES: usize = 63;

/// Upper bound on the pump's blocking wait, so `Drop` stops it promptly
/// even if the daemon never disconnects the event channel.
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Most addresses read from one resolved service before deduplication.
/// The daemon's set is already bounded by the packet; this keeps the copy
/// small.
const MAX_ADDRS_SCANNED: usize = 4 * MAX_MEMBER_ADDRS;

/// Name of the browse pump thread, for debuggers and crash reports.
const BROWSE_THREAD_NAME: &str = "yoink-mdns-browse";

/// Why a typed join address was rejected.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AddressParseError {
    /// The input was empty or only whitespace.
    #[error("empty address")]
    Empty,
    /// Not an IP address or socket address we can connect to. Carries the
    /// user's input, sanitised and cut to 64 characters.
    #[error("invalid socket address or IP: {0}")]
    Invalid(String),
}

/// Errors from starting or updating mDNS advertising and browsing.
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    /// The mDNS daemon refused a request or could not start.
    #[error("mdns error: {0}")]
    Mdns(String),
    /// The browse pump thread could not be started.
    #[error("thread spawn failed: {0}")]
    Thread(String),
}

impl From<mdns_sd::Error> for DiscoveryError {
    fn from(err: mdns_sd::Error) -> Self {
        Self::Mdns(err.to_string())
    }
}

/// What this device advertises while hosting a room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvertisedRoom {
    /// Our protocol major version.
    pub protocol_major: u16,
    /// The room's id.
    pub room_id: RoomId,
    /// The room's display name.
    pub room_name: String,
    /// This device's display name.
    pub host_name: String,
    /// Devices currently in the room, host included.
    pub member_count: u8,
    /// [`yoink_proto::CertFingerprint::prefix_hex`] of our certificate.
    pub host_fp_prefix: String,
    /// The UDP port our QUIC endpoint listens on.
    pub port: u16,
}

impl AdvertisedRoom {
    /// The TXT record for this room. Names are sanitised and cut so each
    /// property fits in one TXT string; the member count is clamped.
    pub fn txt_properties(&self) -> Vec<(String, String)> {
        let room_name = sanitize_name_or_default(&self.room_name, DEFAULT_ROOM_NAME);
        let host_name = sanitize_name_or_default(&self.host_name, DEFAULT_DEVICE_NAME);
        vec![
            (KEY_VERSION.to_owned(), self.protocol_major.to_string()),
            (KEY_ROOM_ID.to_owned(), self.room_id.to_hex()),
            (
                KEY_ROOM_NAME.to_owned(),
                cap_bytes(&room_name, MAX_ADVERTISED_NAME_BYTES).to_owned(),
            ),
            (
                KEY_HOST_NAME.to_owned(),
                cap_bytes(&host_name, MAX_ADVERTISED_NAME_BYTES).to_owned(),
            ),
            (
                KEY_MEMBER_COUNT.to_owned(),
                self.member_count.min(max_room_devices()).to_string(),
            ),
            (
                KEY_FP_PREFIX.to_owned(),
                cap_bytes(&self.host_fp_prefix, FP_PREFIX_HEX_CHARS).to_ascii_lowercase(),
            ),
        ]
    }
}

/// A room seen on the network. Every field is an untrusted hint, already
/// bounded and sanitised; nothing here is trusted until pairing succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredRoom {
    /// The advertised room id.
    pub room_id: RoomId,
    /// Sanitised room name, never empty.
    pub room_name: String,
    /// Sanitised host device name, never empty.
    pub host_name: String,
    /// The host's certificate fingerprint prefix, 8 lowercase hex chars.
    pub host_fp_prefix: String,
    /// The host's protocol major. Rooms with another major are kept so
    /// the UI can show them as incompatible.
    pub protocol_major: u16,
    /// Advertised member count, at most [`MAX_ROOM_DEVICES`].
    pub member_count: u8,
    /// Usable, deduplicated addresses, at most [`MAX_MEMBER_ADDRS`].
    pub addrs: Vec<SocketAddr>,
    /// [`Clock::now_ms`] when this room was last seen.
    pub last_seen_ms: u64,
}

/// The rooms currently visible on the network, keyed by mDNS instance
/// name. Pure state: no I/O, time comes from the injected [`Clock`].
pub struct DiscoveryTable {
    /// Source of `last_seen_ms`.
    clock: Arc<dyn Clock>,
    /// One entry per advertised instance; ordered so ties break the same
    /// way every time.
    by_fullname: BTreeMap<String, DiscoveredRoom>,
}

impl DiscoveryTable {
    /// An empty table reading time from `clock`.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            by_fullname: BTreeMap::new(),
        }
    }

    /// Records a resolved advertisement from raw, untrusted TXT data.
    /// Malformed records are ignored. Returns whether [`rooms`] changed
    /// (a refresh that only moves `last_seen_ms` is not a change).
    ///
    /// [`rooms`]: Self::rooms
    pub fn upsert_raw_txt(
        &mut self,
        fullname: &str,
        props: &[(String, String)],
        addrs: &[IpAddr],
        port: u16,
    ) -> bool {
        if fullname.is_empty() || fullname.len() > MAX_FULLNAME_BYTES {
            return false;
        }
        let Some(mut room) = parse_record(props, addrs, port) else {
            return false;
        };
        let before = self.visible();
        room.last_seen_ms = self.clock.now_ms();
        if !self.by_fullname.contains_key(fullname) {
            while self.by_fullname.len() >= MAX_DISCOVERED_ROOMS {
                self.evict_least_recently_seen();
            }
        }
        self.by_fullname.insert(fullname.to_owned(), room);
        before != self.visible()
    }

    /// Marks an instance as seen now without changing its data. Returns
    /// whether [`rooms`](Self::rooms) changed, which can only happen when
    /// two instances advertise the same room.
    pub fn touch(&mut self, fullname: &str) -> bool {
        let before = self.visible();
        let now = self.clock.now_ms();
        match self.by_fullname.get_mut(fullname) {
            Some(room) => room.last_seen_ms = now,
            None => return false,
        }
        before != self.visible()
    }

    /// Forgets an instance, after a goodbye or a failed verify. Returns
    /// whether [`rooms`](Self::rooms) changed.
    pub fn mark_removed(&mut self, fullname: &str) -> bool {
        let before = self.visible();
        if self.by_fullname.remove(fullname).is_none() {
            return false;
        }
        before != self.visible()
    }

    /// Drops instances not seen for more than [`DISCOVERY_EXPIRY_MS`].
    /// Returns whether [`rooms`](Self::rooms) changed.
    pub fn prune_expired(&mut self) -> bool {
        let before = self.visible();
        let now = self.clock.now_ms();
        let len = self.by_fullname.len();
        self.by_fullname
            .retain(|_, room| now.saturating_sub(room.last_seen_ms) <= DISCOVERY_EXPIRY_MS);
        len != self.by_fullname.len() && before != self.visible()
    }

    /// The rooms to show, sorted by room name, host name and fingerprint
    /// prefix. Instances advertising the same room from the same host
    /// collapse to the most recently seen one.
    pub fn rooms(&self) -> Vec<DiscoveredRoom> {
        let mut best: BTreeMap<(RoomId, &str), &DiscoveredRoom> = BTreeMap::new();
        for room in self.by_fullname.values() {
            let key = (room.room_id, room.host_fp_prefix.as_str());
            match best.get(&key) {
                // Ties keep the first instance in name order.
                Some(seen) if seen.last_seen_ms >= room.last_seen_ms => {}
                _ => {
                    best.insert(key, room);
                }
            }
        }
        let mut rooms: Vec<DiscoveredRoom> = best.into_values().cloned().collect();
        rooms.sort_by(|a, b| {
            (&a.room_name, &a.host_name, &a.host_fp_prefix, a.room_id).cmp(&(
                &b.room_name,
                &b.host_name,
                &b.host_fp_prefix,
                b.room_id,
            ))
        });
        rooms
    }

    /// Every instance name in the table, for the verify loop.
    pub fn fullnames(&self) -> Vec<String> {
        self.by_fullname.keys().cloned().collect()
    }

    /// [`rooms`](Self::rooms) without timestamps, to tell whether anything
    /// a user can see has changed.
    fn visible(&self) -> Vec<DiscoveredRoom> {
        let mut rooms = self.rooms();
        for room in &mut rooms {
            room.last_seen_ms = 0;
        }
        rooms
    }

    /// Removes the entry seen longest ago (first in name order on a tie).
    fn evict_least_recently_seen(&mut self) {
        let oldest = self
            .by_fullname
            .iter()
            .min_by_key(|(_, room)| room.last_seen_ms)
            .map(|(name, _)| name.clone());
        if let Some(name) = oldest {
            self.by_fullname.remove(&name);
        }
    }
}

/// [`MAX_ROOM_DEVICES`] as a `u8`.
fn max_room_devices() -> u8 {
    u8::try_from(MAX_ROOM_DEVICES).unwrap_or(u8::MAX)
}

/// Parses an untrusted TXT record into a room with `last_seen_ms` unset.
/// `None` if a required key is missing or malformed, the port is zero or
/// no address is usable.
fn parse_record(props: &[(String, String)], addrs: &[IpAddr], port: u16) -> Option<DiscoveredRoom> {
    if port == 0 {
        return None;
    }
    let props = props.get(..MAX_TXT_PROPS).unwrap_or(props);
    // TXT keys are case-insensitive (RFC 6763 6.4); the first one wins.
    let get = |key: &str| {
        props
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| cap_bytes(v, MAX_TXT_STRING_BYTES))
    };

    let protocol_major = parse_decimal::<u16>(get(KEY_VERSION)?)?;
    let room_id = RoomId::from_hex(get(KEY_ROOM_ID)?)?;
    let fp = get(KEY_FP_PREFIX)?;
    let fp_ok = fp.len() == FP_PREFIX_HEX_CHARS
        && fp
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !fp_ok {
        return None;
    }
    let room_name = sanitize_name_or_default(get(KEY_ROOM_NAME).unwrap_or(""), DEFAULT_ROOM_NAME);
    let host_name = sanitize_name_or_default(get(KEY_HOST_NAME).unwrap_or(""), DEFAULT_DEVICE_NAME);
    let member_count = get(KEY_MEMBER_COUNT)
        .and_then(parse_decimal::<u64>)
        .map_or(0, |n| {
            u8::try_from(n.min(u64::from(max_room_devices()))).unwrap_or(0)
        });

    let mut seen = HashSet::new();
    let addrs: Vec<SocketAddr> = addrs
        .iter()
        .copied()
        .filter(|ip| is_connectable(*ip))
        .filter(|ip| seen.insert(*ip))
        .take(MAX_MEMBER_ADDRS)
        .map(|ip| SocketAddr::new(ip, port))
        .collect();
    if addrs.is_empty() {
        return None;
    }

    Some(DiscoveredRoom {
        room_id,
        room_name,
        host_name,
        host_fp_prefix: fp.to_owned(),
        protocol_major,
        member_count,
        addrs,
        last_seen_ms: 0,
    })
}

/// Parses plain ASCII decimal digits: no sign, spaces or other digits.
fn parse_decimal<T: std::str::FromStr>(s: &str) -> Option<T> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// The longest prefix of `s` that is at most `max` bytes and ends on a
/// character boundary.
fn cap_bytes(s: &str, max: usize) -> &str {
    let mut end = max.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.get(..end).unwrap_or("")
}

/// Whether `ip` could be the address of a peer: not unspecified,
/// multicast or the IPv4 limited broadcast address, also when written as
/// an IPv4-mapped IPv6 address.
fn is_connectable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_unspecified() && !v4.is_multicast() && !v4.is_broadcast(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_connectable(IpAddr::V4(v4)),
            None => !v6.is_unspecified() && !v6.is_multicast(),
        },
    }
}

/// Orders `candidates` for connection attempts, best first, removing
/// duplicates and keeping input order within each group:
///
/// 1. IPv4 in the same /24 as one of `local_ipv4s` (so a host-only
///    VMware/VirtualBox adapter's private /24 does not beat the real LAN);
/// 2. other private IPv4 (10/8, 172.16/12, 192.168/16);
/// 3. other IPv4;
/// 4. global and unique-local IPv6;
/// 5. link-local IPv6;
/// 6. IPv4 link-local (169.254/16), loopback and anything unusable.
pub fn sort_candidate_addrs(
    candidates: &[SocketAddr],
    local_ipv4s: &[Ipv4Addr],
) -> Vec<SocketAddr> {
    let mut seen = HashSet::new();
    let mut unique: Vec<SocketAddr> = candidates
        .iter()
        .copied()
        .filter(|addr| seen.insert(*addr))
        .collect();
    // `sort_by_key` is stable.
    unique.sort_by_key(|addr| candidate_rank(addr.ip(), local_ipv4s));
    unique
}

/// The group of [`sort_candidate_addrs`] an address falls in; lower is
/// better.
fn candidate_rank(ip: IpAddr, local_ipv4s: &[Ipv4Addr]) -> u8 {
    /// IPv4 sharing a /24 with this machine.
    const SAME_SUBNET: u8 = 0;
    /// Other RFC 1918 IPv4.
    const PRIVATE_V4: u8 = 1;
    /// Any other routable IPv4.
    const OTHER_V4: u8 = 2;
    /// Global or unique-local IPv6.
    const ROUTABLE_V6: u8 = 3;
    /// IPv6 link-local: needs a scope id to be useful.
    const LINK_LOCAL_V6: u8 = 4;
    /// Last resort.
    const UNLIKELY: u8 = 5;

    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    };
    if !is_connectable(ip) || ip.is_loopback() {
        return UNLIKELY;
    }
    match ip {
        IpAddr::V4(v4) if v4.is_link_local() => UNLIKELY,
        IpAddr::V4(v4) => {
            let same_24 = |local: &Ipv4Addr| {
                !local.is_link_local()
                    && !local.is_loopback()
                    && local.octets()[..3] == v4.octets()[..3]
            };
            if local_ipv4s.iter().any(same_24) {
                SAME_SUBNET
            } else if v4.is_private() {
                PRIVATE_V4
            } else {
                OTHER_V4
            }
        }
        IpAddr::V6(v6) if v6.is_unicast_link_local() => LINK_LOCAL_V6,
        IpAddr::V6(_) => ROUTABLE_V6,
    }
}

/// Parses an address typed by the user for joining where mDNS is blocked:
/// `1.2.3.4`, `1.2.3.4:5000`, `fe80::1`, `[::1]` or `[::1]:5000`. A bare
/// IP gets `default_port`. Host names, port 0, unspecified, multicast and
/// broadcast addresses and inputs over 100 characters are rejected.
pub fn parse_join_address(input: &str, default_port: u16) -> Result<SocketAddr, AddressParseError> {
    let text = input.trim();
    if text.is_empty() {
        return Err(AddressParseError::Empty);
    }
    let invalid = || AddressParseError::Invalid(sanitize_name(text, MAX_ECHO_CHARS));
    if text.chars().count() > MAX_JOIN_INPUT_CHARS {
        return Err(invalid());
    }
    let addr = if let Ok(addr) = text.parse::<SocketAddr>() {
        addr
    } else if let Ok(ip) = text.parse::<IpAddr>() {
        SocketAddr::new(ip, default_port)
    } else if let Some(ip) = text
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .and_then(|inner| inner.parse::<std::net::Ipv6Addr>().ok())
    {
        SocketAddr::new(IpAddr::V6(ip), default_port)
    } else {
        return Err(invalid());
    };
    if addr.port() == 0 || !is_connectable(addr.ip()) {
        return Err(invalid());
    }
    Ok(addr)
}

/// Reduces `raw` to a DNS label: ASCII letters, digits and `-`, at most 63
/// bytes, no leading or trailing `-`.
fn dns_label(raw: &str) -> String {
    let label: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(MAX_LABEL_BYTES)
        .collect();
    label.trim_matches('-').to_owned()
}

/// Builds the service record for `room` under `instance`.
fn service_info(room: &AdvertisedRoom, instance: &str) -> Result<ServiceInfo, DiscoveryError> {
    let host = format!("{instance}.local.");
    let props = room.txt_properties();
    let mut info = ServiceInfo::new(
        MDNS_SERVICE_TYPE,
        instance,
        &host,
        "",
        room.port,
        &props[..],
    )?
    .enable_addr_auto();
    info.set_host_ttl(ADVERTISED_TTL_SECS)?;
    info.set_other_ttl(ADVERTISED_TTL_SECS)?;
    Ok(info)
}

/// Advertises one hosted room. Dropping it unregisters the service (the
/// daemon sends goodbye packets) and stops the daemon.
pub struct MdnsAdvertiser {
    /// The daemon owning the registration.
    daemon: ServiceDaemon,
    /// The registered instance's full name.
    fullname: String,
    /// The sanitised instance name, reused by [`update`](Self::update).
    instance: String,
}

impl MdnsAdvertiser {
    /// Starts advertising `room`. `instance_name` is reduced to an ASCII
    /// DNS label; if nothing is left, `yoink-<fp prefix>-<room short hex>`
    /// is used.
    pub fn start(room: &AdvertisedRoom, instance_name: &str) -> Result<Self, DiscoveryError> {
        let mut instance = dns_label(instance_name);
        if instance.is_empty() {
            instance = dns_label(&format!(
                "yoink-{}-{}",
                room.host_fp_prefix,
                room.room_id.short_hex()
            ));
        }
        let info = service_info(room, &instance)?;
        let fullname = info.get_fullname().to_owned();
        let daemon = ServiceDaemon::new()?;
        if let Err(err) = daemon.register(info) {
            let _ = daemon.shutdown();
            return Err(err.into());
        }
        Ok(Self {
            daemon,
            fullname,
            instance,
        })
    }

    /// Re-announces the room with new details (name, member count, port)
    /// under the same instance name.
    pub fn update(&mut self, room: &AdvertisedRoom) -> Result<(), DiscoveryError> {
        let info = service_info(room, &self.instance)?;
        self.daemon.register(info)?;
        Ok(())
    }
}

impl Drop for MdnsAdvertiser {
    fn drop(&mut self) {
        // Best effort: the daemon also sends goodbyes for anything still
        // registered when it shuts down.
        if self.daemon.unregister(&self.fullname).is_err() {
            tracing::debug!("mdns unregister failed");
        }
        if self.daemon.shutdown().is_err() {
            tracing::debug!("mdns advertiser shutdown failed");
        }
    }
}

/// Locks the shared table, recovering it if a holder panicked: the table
/// has no invariants a half-finished update could break.
fn lock_table(table: &Mutex<DiscoveryTable>) -> MutexGuard<'_, DiscoveryTable> {
    table.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Browses for Yoink rooms, keeping a shared [`DiscoveryTable`] current
/// and calling `on_change` whenever its [`rooms`](DiscoveryTable::rooms)
/// change. Dropping it stops the pump thread and the daemon.
pub struct MdnsBrowser {
    /// The daemon, kept to shut it down.
    daemon: ServiceDaemon,
    /// Tells the pump thread to exit.
    stop: Arc<AtomicBool>,
    /// The pump thread, joined on drop.
    thread: Option<JoinHandle<()>>,
}

impl MdnsBrowser {
    /// Starts browsing for [`MDNS_SERVICE_TYPE`]. `on_change` runs on the
    /// pump thread with the table unlocked.
    pub fn start(
        table: Arc<Mutex<DiscoveryTable>>,
        on_change: Box<dyn Fn() + Send + 'static>,
    ) -> Result<Self, DiscoveryError> {
        let daemon = ServiceDaemon::new()?;
        let events = match daemon.browse(MDNS_SERVICE_TYPE) {
            Ok(events) => events,
            Err(err) => {
                let _ = daemon.shutdown();
                return Err(err.into());
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let pump = Pump {
            daemon: daemon.clone(),
            table,
            on_change,
            stop: Arc::clone(&stop),
        };
        let spawned = std::thread::Builder::new()
            .name(BROWSE_THREAD_NAME.to_owned())
            .spawn(move || pump.run(events));
        match spawned {
            Ok(thread) => Ok(Self {
                daemon,
                stop,
                thread: Some(thread),
            }),
            Err(err) => {
                let _ = daemon.shutdown();
                Err(DiscoveryError::Thread(err.to_string()))
            }
        }
    }
}

impl Drop for MdnsBrowser {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Shutting the daemon down drops its event senders, which wakes the
        // pump at once; the stop flag covers the rest.
        if self.daemon.shutdown().is_err() {
            tracing::debug!("mdns browser shutdown failed");
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::debug!("mdns browse thread panicked");
        }
    }
}

/// State owned by the browse pump thread.
struct Pump {
    /// A handle to the browser's daemon.
    daemon: ServiceDaemon,
    /// The shared table to keep current.
    table: Arc<Mutex<DiscoveryTable>>,
    /// Called when the visible rooms change.
    on_change: Box<dyn Fn() + Send + 'static>,
    /// Set by [`MdnsBrowser`]'s `Drop`.
    stop: Arc<AtomicBool>,
}

impl Pump {
    /// Processes events until stopped or the daemon goes away.
    fn run(self, mut current: Receiver<ServiceEvent>) {
        // The receiver replaced by the last refresh; drained until the next
        // one in case the daemon sent to it before switching.
        let mut previous: Option<Receiver<ServiceEvent>> = None;
        let mut next_tick = Instant::now() + BROWSE_REFRESH_INTERVAL;
        let mut ticks: u32 = 0;

        while !self.stop.load(Ordering::SeqCst) {
            let mut changed = false;
            if let Some(old) = &previous {
                loop {
                    match old.try_recv() {
                        Ok(event) => changed |= self.handle(event),
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            previous = None;
                            break;
                        }
                    }
                }
            }

            let now = Instant::now();
            if now >= next_tick {
                next_tick = now + BROWSE_REFRESH_INTERVAL;
                ticks = ticks.wrapping_add(1);
                let requery = ticks.is_multiple_of(NETWORK_REQUERY_EVERY_TICKS);
                match self.refresh(requery) {
                    Some(fresh) => previous = Some(std::mem::replace(&mut current, fresh)),
                    None if self.daemon_gone() => break,
                    None => {}
                }
                changed |= self.verify_and_prune();
            } else {
                let wait = next_tick
                    .saturating_duration_since(now)
                    .min(STOP_POLL_INTERVAL);
                match current.recv_timeout(wait) {
                    Ok(event) => changed |= self.handle(event),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        if self.stop.load(Ordering::SeqCst) {
                            break;
                        }
                        // The daemon dropped our subscription (for example
                        // its channel filled up); subscribe again.
                        match self.daemon.browse(MDNS_SERVICE_TYPE) {
                            Ok(fresh) => current = fresh,
                            Err(_) => break,
                        }
                    }
                }
            }

            if changed {
                (self.on_change)();
            }
        }
    }

    /// Asks the daemon to re-emit its cached rooms (or, if `requery`, to
    /// also query the network). Returns the receiver all later events
    /// arrive on.
    fn refresh(&self, requery: bool) -> Option<Receiver<ServiceEvent>> {
        let fresh = if requery {
            self.daemon.browse(MDNS_SERVICE_TYPE)
        } else {
            self.daemon.browse_cache(MDNS_SERVICE_TYPE)
        };
        match fresh {
            Ok(fresh) => Some(fresh),
            Err(_) => {
                tracing::debug!("mdns browse refresh failed");
                None
            }
        }
    }

    /// Whether the daemon has shut down.
    fn daemon_gone(&self) -> bool {
        matches!(self.daemon.status(), Err(mdns_sd::Error::DaemonShutdown))
            || self.stop.load(Ordering::SeqCst)
    }

    /// Asks the daemon to verify every known instance, then prunes expired
    /// entries. Returns whether the visible rooms changed.
    fn verify_and_prune(&self) -> bool {
        let fullnames = lock_table(&self.table).fullnames();
        for fullname in fullnames {
            if self.daemon.verify(fullname, VERIFY_TIMEOUT).is_err() {
                tracing::debug!("mdns verify request failed");
                break;
            }
        }
        lock_table(&self.table).prune_expired()
    }

    /// Applies one daemon event to the table. Returns whether the visible
    /// rooms changed.
    fn handle(&self, event: ServiceEvent) -> bool {
        match event {
            ServiceEvent::ServiceResolved(service) => {
                let props: Vec<(String, String)> = service
                    .txt_properties
                    .iter()
                    .take(MAX_TXT_PROPS)
                    .map(|p| {
                        (
                            cap_bytes(p.key(), MAX_TXT_STRING_BYTES).to_owned(),
                            cap_bytes(p.val_str(), MAX_TXT_STRING_BYTES).to_owned(),
                        )
                    })
                    .collect();
                let addrs: Vec<IpAddr> = service
                    .addresses
                    .iter()
                    .take(MAX_ADDRS_SCANNED)
                    .map(|scoped| scoped.to_ip_addr())
                    .collect();
                lock_table(&self.table).upsert_raw_txt(
                    &service.fullname,
                    &props,
                    &addrs,
                    service.port,
                )
            }
            ServiceEvent::ServiceRemoved(_, fullname) => {
                lock_table(&self.table).mark_removed(&fullname)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::net::{Ipv6Addr, SocketAddrV4};
    use std::time::Duration;

    use yoink_platform::SystemClock;
    use yoink_proto::{CertFingerprint, DEFAULT_DEVICE_NAME, DEFAULT_ROOM_NAME, MAX_NAME_CHARS};
    use yoink_testkit::FakeClock;

    const START_UNIX_SECS: u64 = 1_700_000_000;
    const RID_A: &str = "00112233445566778899aabbccddeeff";
    const RID_B: &str = "ffeeddccbbaa99887766554433221100";
    const FP_A: &str = "1a2b3c4d";
    const FP_B: &str = "deadbeef";
    const PORT: u16 = 5000;

    fn fixture() -> (Arc<FakeClock>, DiscoveryTable) {
        let clock = Arc::new(FakeClock::new(START_UNIX_SECS));
        let table = DiscoveryTable::new(clock.clone());
        (clock, table)
    }

    fn props(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn record(rid: &str, rn: &str, hn: &str, fp: &str) -> Vec<(String, String)> {
        props(&[
            ("v", "1"),
            ("rid", rid),
            ("rn", rn),
            ("hn", hn),
            ("mc", "2"),
            ("fp", fp),
        ])
    }

    fn lan_ip() -> Vec<IpAddr> {
        vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 7))]
    }

    fn fullname(instance: &str) -> String {
        format!("{instance}.{MDNS_SERVICE_TYPE}")
    }

    /// Replaces one key's value in a valid record.
    fn with(key: &str, value: &str) -> Vec<(String, String)> {
        let mut p = record(RID_A, "Office", "OJAS_PREDATOR", FP_A);
        for (k, v) in &mut p {
            if k == key {
                *v = value.to_owned();
            }
        }
        p
    }

    /// A valid record with one key removed.
    fn without(key: &str) -> Vec<(String, String)> {
        record(RID_A, "Office", "OJAS_PREDATOR", FP_A)
            .into_iter()
            .filter(|(k, _)| k != key)
            .collect()
    }

    fn accepts(p: &[(String, String)]) -> bool {
        let (_clock, mut table) = fixture();
        let changed = table.upsert_raw_txt(&fullname("a"), p, &lan_ip(), PORT);
        assert_eq!(changed, table.rooms().len() == 1);
        changed
    }

    #[test]
    fn txt_malformed_missing_keys_and_overlong_values_handled_safely() {
        // The baseline record is accepted.
        assert!(accepts(&record(RID_A, "Office", "OJAS_PREDATOR", FP_A)));

        // The required keys are required.
        for key in ["v", "rid", "fp"] {
            assert!(!accepts(&without(key)), "accepted a record without {key}");
        }
        // The optional ones fall back to defaults.
        assert!(accepts(&without("rn")));
        assert!(accepts(&without("hn")));
        assert!(accepts(&without("mc")));

        // Protocol major must be a plain decimal u16.
        for bad in ["", "abc", "1.0", "+1", "-1", "70000", " 1", "１"] {
            assert!(!accepts(&with("v", bad)), "accepted v={bad:?}");
        }
        // Incompatible majors are kept so the UI can show them as such.
        let (_clock, mut table) = fixture();
        assert!(table.upsert_raw_txt(&fullname("a"), &with("v", "7"), &lan_ip(), PORT));
        assert_eq!(table.rooms()[0].protocol_major, 7);

        // Room id: exactly 32 hex characters.
        for bad in [
            "",
            &RID_A[..31],
            &format!("{RID_A}0"),
            &"zz".repeat(16),
            &"é".repeat(16),
        ] {
            assert!(!accepts(&with("rid", bad)), "accepted rid={bad:?}");
        }
        // Fingerprint prefix: exactly 8 lowercase hex characters.
        for bad in [
            "",
            "1a2b3c4",
            "1a2b3c4d5",
            "zzzzzzzz",
            "1A2B3C4D",
            "1a2b 3c4",
        ] {
            assert!(!accepts(&with("fp", bad)), "accepted fp={bad:?}");
        }

        // Overlong names are cut, never rejected and never a panic.
        let (_clock, mut table) = fixture();
        let long = "x".repeat(1000);
        assert!(table.upsert_raw_txt(&fullname("a"), &with("rn", &long), &lan_ip(), PORT));
        assert_eq!(table.rooms()[0].room_name, "x".repeat(MAX_NAME_CHARS));
        let multibyte = "😀".repeat(300);
        let (_clock, mut table) = fixture();
        assert!(table.upsert_raw_txt(&fullname("b"), &with("hn", &multibyte), &lan_ip(), PORT));
        // The raw value is first cut to a TXT string's 255 bytes (63 of
        // these 4-byte characters), on a character boundary.
        assert_eq!(table.rooms()[0].host_name, "😀".repeat(63));

        // Member count: invalid gives 0, large values are clamped.
        for (raw, expected) in [
            ("3", 3u8),
            ("abc", 0),
            ("-1", 0),
            ("", 0),
            ("200", 5),
            ("999", 5),
            ("99999999999999999999999", 0),
        ] {
            let (_clock, mut table) = fixture();
            assert!(table.upsert_raw_txt(&fullname("a"), &with("mc", raw), &lan_ip(), PORT));
            assert_eq!(table.rooms()[0].member_count, expected, "mc={raw:?}");
        }

        // Only the first 32 properties are considered: a record padded with
        // junk before the real keys is ignored...
        let mut padded: Vec<(String, String)> = (0..32)
            .map(|i| (format!("x{i}"), "junk".to_owned()))
            .collect();
        padded.extend(record(RID_A, "Office", "OJAS_PREDATOR", FP_A));
        assert_eq!(padded.len(), 38);
        assert!(!accepts(&padded));
        // ...while junk after the real keys is harmless.
        let mut trailing = record(RID_A, "Office", "OJAS_PREDATOR", FP_A);
        trailing.extend((0..34).map(|i| (format!("x{i}"), "junk".to_owned())));
        assert_eq!(trailing.len(), 40);
        assert!(accepts(&trailing));

        // Duplicate keys: the first one wins, case-insensitively.
        let (_clock, mut table) = fixture();
        let mut dup = record(RID_A, "First", "OJAS_PREDATOR", FP_A);
        dup.extend(props(&[("rid", RID_B), ("RN", "Second"), ("fp", FP_B)]));
        assert!(table.upsert_raw_txt(&fullname("a"), &dup, &lan_ip(), PORT));
        let room = &table.rooms()[0];
        assert_eq!(room.room_id, RoomId::from_hex(RID_A).unwrap());
        assert_eq!(room.room_name, "First");
        assert_eq!(room.host_fp_prefix, FP_A);
        let mut bad_first = props(&[("fp", "nope")]);
        bad_first.extend(record(RID_A, "Office", "OJAS_PREDATOR", FP_A));
        assert!(!accepts(&bad_first));

        // Port 0, an overlong fullname or no usable address: ignored.
        let good = record(RID_A, "Office", "OJAS_PREDATOR", FP_A);
        let (_clock, mut table) = fixture();
        assert!(!table.upsert_raw_txt(&fullname("a"), &good, &lan_ip(), 0));
        let long_name = fullname(&"a".repeat(300));
        assert!(long_name.len() > 255);
        assert!(!table.upsert_raw_txt(&long_name, &good, &lan_ip(), PORT));
        assert!(!table.upsert_raw_txt("", &good, &lan_ip(), PORT));
        assert!(!table.upsert_raw_txt(&fullname("a"), &good, &[], PORT));
        let unusable = [
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V4(Ipv4Addr::BROADCAST),
            IpAddr::V4(Ipv4Addr::new(224, 0, 0, 251)),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        ];
        assert!(!table.upsert_raw_txt(&fullname("a"), &good, &unusable, PORT));
        assert!(table.rooms().is_empty());

        // Addresses are deduplicated and capped.
        let many: Vec<IpAddr> = (0..40u8)
            .map(|i| IpAddr::V4(Ipv4Addr::new(10, 0, 0, i % 20)))
            .collect();
        assert!(table.upsert_raw_txt(&fullname("a"), &good, &many, PORT));
        let addrs = &table.rooms()[0].addrs;
        assert_eq!(addrs.len(), MAX_MEMBER_ADDRS);
        let mut unique = addrs.clone();
        unique.dedup();
        assert_eq!(&unique, addrs);
        assert!(addrs.iter().all(|a| a.port() == PORT));
        assert_eq!(addrs[0], SocketAddr::new(many[0], PORT));
    }

    #[test]
    fn txt_strips_control_and_bidi_override_characters() {
        let (_clock, mut table) = fixture();
        let rn = "\u{202E}evil\u{1b}[31m\r\nname\u{200F}\u{FEFF}";
        let hn = "\u{2066}host\u{7}\tpc\u{2069}";
        assert!(table.upsert_raw_txt(
            &fullname("a"),
            &record(RID_A, rn, hn, FP_A),
            &lan_ip(),
            PORT
        ));
        let room = &table.rooms()[0];
        assert_eq!(room.room_name, "evil[31m  name");
        assert_eq!(room.host_name, "host pc");
        assert!(!room.room_name.chars().any(char::is_control));

        // Names that sanitise to nothing fall back to the defaults.
        let (_clock, mut table) = fixture();
        let p = record(RID_A, "\u{202E}\u{200E}\u{7}", " \t ", FP_A);
        assert!(table.upsert_raw_txt(&fullname("a"), &p, &lan_ip(), PORT));
        let room = &table.rooms()[0];
        assert_eq!(room.room_name, DEFAULT_ROOM_NAME);
        assert_eq!(room.host_name, DEFAULT_DEVICE_NAME);

        // Our own advertisements are clean before they leave the machine.
        let advertised = AdvertisedRoom {
            protocol_major: 1,
            room_id: RoomId::from_hex(RID_A).unwrap(),
            room_name: rn.to_owned(),
            host_name: hn.to_owned(),
            member_count: 1,
            host_fp_prefix: FP_A.to_owned(),
            port: PORT,
        };
        for (key, value) in advertised.txt_properties() {
            assert!(
                !value.chars().any(|c| c.is_control() || c == '\u{202E}'),
                "{key} not sanitised"
            );
        }
    }

    #[test]
    fn two_rooms_with_same_name_distinguished_by_host_and_fp_prefix() {
        let (clock, mut table) = fixture();
        assert!(table.upsert_raw_txt(
            &fullname("b"),
            &record(RID_B, "Office", "ZED", FP_B),
            &lan_ip(),
            PORT
        ));
        assert!(table.upsert_raw_txt(
            &fullname("a"),
            &record(RID_A, "Office", "ALPHA", FP_A),
            &lan_ip(),
            PORT
        ));
        let rooms = table.rooms();
        assert_eq!(rooms.len(), 2);
        // Same room name: ordered by host name, then fingerprint prefix.
        assert_eq!(rooms[0].host_name, "ALPHA");
        assert_eq!(rooms[0].host_fp_prefix, FP_A);
        assert_eq!(rooms[1].host_name, "ZED");
        assert_eq!(rooms[1].host_fp_prefix, FP_B);

        // Same room and host names: the fingerprint prefix tells them apart.
        let (_clock2, mut table2) = fixture();
        table2.upsert_raw_txt(
            &fullname("x"),
            &record(RID_A, "Office", "PC", FP_B),
            &lan_ip(),
            PORT,
        );
        table2.upsert_raw_txt(
            &fullname("y"),
            &record(RID_B, "Office", "PC", FP_A),
            &lan_ip(),
            PORT,
        );
        let rooms2 = table2.rooms();
        assert_eq!(rooms2.len(), 2);
        assert_eq!(rooms2[0].host_fp_prefix, FP_A);
        assert_eq!(rooms2[1].host_fp_prefix, FP_B);

        // The same room from the same host under a second instance name
        // collapses to the most recently seen one.
        clock.advance(Duration::from_secs(1));
        let other_ip = [IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9))];
        assert!(table.upsert_raw_txt(
            &fullname("a-again"),
            &record(RID_A, "Office", "ALPHA", FP_A),
            &other_ip,
            PORT
        ));
        let rooms = table.rooms();
        assert_eq!(rooms.len(), 2);
        assert_eq!(rooms[0].addrs, vec![SocketAddr::new(other_ip[0], PORT)]);
        assert_eq!(rooms[0].last_seen_ms, 1_000);
        assert_eq!(table.fullnames().len(), 3);

        // Order does not depend on insertion order.
        let (_c3, mut table3) = fixture();
        table3.upsert_raw_txt(
            &fullname("a"),
            &record(RID_A, "Office", "ALPHA", FP_A),
            &lan_ip(),
            PORT,
        );
        table3.upsert_raw_txt(
            &fullname("b"),
            &record(RID_B, "Office", "ZED", FP_B),
            &lan_ip(),
            PORT,
        );
        let names = |t: &DiscoveryTable| -> Vec<String> {
            t.rooms().into_iter().map(|r| r.host_name).collect()
        };
        let mut table_fresh = fixture().1;
        table_fresh.upsert_raw_txt(
            &fullname("b"),
            &record(RID_B, "Office", "ZED", FP_B),
            &lan_ip(),
            PORT,
        );
        table_fresh.upsert_raw_txt(
            &fullname("a"),
            &record(RID_A, "Office", "ALPHA", FP_A),
            &lan_ip(),
            PORT,
        );
        assert_eq!(names(&table3), names(&table_fresh));
    }

    #[test]
    fn stopped_advertisement_expires_within_ten_seconds() {
        let (clock, mut table) = fixture();
        let p = record(RID_A, "Office", "PC", FP_A);
        assert!(table.upsert_raw_txt(&fullname("a"), &p, &lan_ip(), PORT));

        clock.advance(Duration::from_secs(8));
        assert!(!table.prune_expired());
        assert_eq!(table.rooms().len(), 1);
        // Exactly at the limit it is still shown.
        clock.advance(Duration::from_secs(1));
        assert!(!table.prune_expired());
        assert_eq!(table.rooms().len(), 1);
        clock.advance(Duration::from_secs(1));
        assert!(table.prune_expired());
        assert!(table.rooms().is_empty());
        assert!(table.fullnames().is_empty());

        // A refresh keeps a live advertisement visible indefinitely.
        let (clock, mut table) = fixture();
        assert!(table.upsert_raw_txt(&fullname("a"), &p, &lan_ip(), PORT));
        clock.advance(Duration::from_secs(6));
        // A refresh that changes nothing visible reports no change.
        assert!(!table.touch(&fullname("a")));
        clock.advance(Duration::from_secs(6));
        assert!(!table.prune_expired());
        assert!(!table.upsert_raw_txt(&fullname("a"), &p, &lan_ip(), PORT));
        assert_eq!(table.rooms()[0].last_seen_ms, 12_000);
        clock.advance(Duration::from_secs(8));
        assert!(!table.prune_expired());
        assert_eq!(table.rooms().len(), 1);
        clock.advance(Duration::from_secs(2));
        assert!(table.prune_expired());
        assert!(table.rooms().is_empty());

        // Touching an unknown instance does nothing.
        assert!(!table.touch(&fullname("ghost")));
        assert!(table.rooms().is_empty());
    }

    #[test]
    fn service_removed_event_drops_room_immediately() {
        let (clock, mut table) = fixture();
        let p = record(RID_A, "Office", "PC", FP_A);
        assert!(table.upsert_raw_txt(&fullname("a"), &p, &lan_ip(), PORT));
        assert!(table.upsert_raw_txt(
            &fullname("b"),
            &record(RID_B, "Lab", "PC", FP_B),
            &lan_ip(),
            PORT
        ));
        assert!(table.mark_removed(&fullname("a")));
        let rooms = table.rooms();
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0].room_name, "Lab");
        // Unknown or already removed instances change nothing.
        assert!(!table.mark_removed(&fullname("a")));
        assert!(!table.mark_removed(&fullname("ghost")));

        // Removing one of two collapsed instances leaves the other shown.
        clock.advance(Duration::from_secs(1));
        assert!(table.upsert_raw_txt(&fullname("a1"), &p, &lan_ip(), PORT));
        clock.advance(Duration::from_secs(1));
        let other_ip = [IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9))];
        assert!(table.upsert_raw_txt(&fullname("a2"), &p, &other_ip, PORT));
        assert_eq!(table.rooms().len(), 2);
        assert!(table.mark_removed(&fullname("a2")));
        let rooms = table.rooms();
        assert_eq!(rooms.len(), 2);
        let office = rooms.iter().find(|r| r.room_name == "Office").unwrap();
        assert_eq!(office.addrs, vec![SocketAddr::new(lan_ip()[0], PORT)]);
    }

    #[test]
    fn table_is_bounded_and_evicts_least_recently_seen() {
        let (clock, mut table) = fixture();
        let rid = |i: usize| format!("{i:032x}");
        for i in 0..=MAX_DISCOVERED_ROOMS {
            let p = record(&rid(i), &format!("Room {i}"), "PC", FP_A);
            assert!(table.upsert_raw_txt(&fullname(&format!("r{i}")), &p, &lan_ip(), PORT));
            clock.advance(Duration::from_millis(1));
        }
        let rooms = table.rooms();
        assert_eq!(rooms.len(), MAX_DISCOVERED_ROOMS);
        assert_eq!(table.fullnames().len(), MAX_DISCOVERED_ROOMS);
        let has = |rooms: &[DiscoveredRoom], i: usize| {
            rooms
                .iter()
                .any(|r| r.room_id == RoomId::from_hex(&rid(i)).unwrap())
        };
        assert!(!has(&rooms, 0), "the oldest room survived");
        assert!(has(&rooms, 1));
        assert!(has(&rooms, MAX_DISCOVERED_ROOMS));

        // A refreshed room is no longer the eviction candidate.
        assert!(!table.touch(&fullname("r1")));
        let p = record(&rid(1000), "Newcomer", "PC", FP_A);
        assert!(table.upsert_raw_txt(&fullname("new"), &p, &lan_ip(), PORT));
        let rooms = table.rooms();
        assert_eq!(rooms.len(), MAX_DISCOVERED_ROOMS);
        assert!(has(&rooms, 1));
        assert!(!has(&rooms, 2), "the least recently seen room survived");
        assert!(has(&rooms, 1000));

        // Updating a known instance never evicts anything.
        let p = record(&rid(1000), "Renamed", "PC", FP_A);
        assert!(table.upsert_raw_txt(&fullname("new"), &p, &lan_ip(), PORT));
        assert_eq!(table.rooms().len(), MAX_DISCOVERED_ROOMS);
        assert!(has(&table.rooms(), 3));
    }

    #[test]
    fn sort_candidate_addrs_prefers_same_24_subnet_over_virtual_adapters() {
        let sa = |s: &str| s.parse::<SocketAddr>().unwrap();
        let local = [Ipv4Addr::new(192, 168, 1, 20)];
        let candidates = [
            sa("192.168.56.1:5000"), // VMware/VirtualBox host-only adapter
            sa("169.254.3.3:5000"),
            sa("[fe80::1]:5000"),
            sa("10.0.0.5:5000"),
            sa("192.168.1.7:5000"),
            sa("127.0.0.1:5000"),
            sa("[2001:db8::1]:5000"),
            sa("8.8.8.8:5000"),
            sa("[fd00::1]:5000"),
            sa("[::1]:5000"),
            sa("192.168.1.7:5000"), // duplicate
            sa("172.16.4.4:5000"),
            sa("192.168.1.7:6000"), // same IP, other port: kept
        ];
        let sorted = sort_candidate_addrs(&candidates, &local);
        let expected = [
            sa("192.168.1.7:5000"),
            sa("192.168.1.7:6000"),
            sa("192.168.56.1:5000"),
            sa("10.0.0.5:5000"),
            sa("172.16.4.4:5000"),
            sa("8.8.8.8:5000"),
            sa("[2001:db8::1]:5000"),
            sa("[fd00::1]:5000"),
            sa("[fe80::1]:5000"),
            sa("169.254.3.3:5000"),
            sa("127.0.0.1:5000"),
            sa("[::1]:5000"),
        ];
        assert_eq!(sorted, expected);

        // Deterministic and idempotent.
        assert_eq!(sort_candidate_addrs(&sorted, &local), sorted);
        // Without a matching local subnet the VMnet address is just another
        // private one, and input order is kept within a group.
        let no_local = sort_candidate_addrs(&candidates, &[]);
        assert_eq!(no_local[0], sa("192.168.56.1:5000"));
        assert_eq!(no_local[1], sa("10.0.0.5:5000"));
        assert_eq!(no_local[2], sa("192.168.1.7:5000"));
        assert!(sort_candidate_addrs(&[], &local).is_empty());
        // Link-local local addresses never promote link-local candidates.
        let ll = sort_candidate_addrs(
            &[sa("169.254.3.3:1"), sa("10.0.0.5:1")],
            &[Ipv4Addr::new(169, 254, 3, 1)],
        );
        assert_eq!(ll[0], sa("10.0.0.5:1"));
    }

    #[test]
    fn parse_join_address_accepts_ipv4_ipv6_and_default_port_and_rejects_garbage() {
        let v4 =
            |a, b, c, d, port| SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), port));
        let v6 = |s: &str, port| SocketAddr::new(IpAddr::V6(s.parse().unwrap()), port);

        assert_eq!(
            parse_join_address("192.168.1.7", PORT),
            Ok(v4(192, 168, 1, 7, PORT))
        );
        assert_eq!(
            parse_join_address("  10.0.0.5:6000 \n", PORT),
            Ok(v4(10, 0, 0, 5, 6000))
        );
        assert_eq!(
            parse_join_address("127.0.0.1:1", PORT),
            Ok(v4(127, 0, 0, 1, 1))
        );
        assert_eq!(parse_join_address("::1", PORT), Ok(v6("::1", PORT)));
        assert_eq!(parse_join_address("fe80::1", PORT), Ok(v6("fe80::1", PORT)));
        assert_eq!(parse_join_address("[::1]:6000", PORT), Ok(v6("::1", 6000)));
        assert_eq!(
            parse_join_address("[fd00::7]", PORT),
            Ok(v6("fd00::7", PORT))
        );

        assert_eq!(parse_join_address("", PORT), Err(AddressParseError::Empty));
        assert_eq!(
            parse_join_address(" \t\r\n", PORT),
            Err(AddressParseError::Empty)
        );

        for bad in [
            "example.com",
            "localhost:5000",
            "my-pc.local",
            "1.2.3",
            "1.2.3.4.5",
            "1.2.3.4:0",
            "1.2.3.4:65536",
            "1.2.3.4:",
            "1.2.3.4:5000:6",
            "[::1]:0",
            "[::1",
            "::1]:5000",
            "0.0.0.0",
            "0.0.0.0:5000",
            "::",
            "[::]:5000",
            "224.0.0.251",
            "239.1.2.3:5000",
            "255.255.255.255",
            "ff02::fb",
            "::ffff:0.0.0.0",
            "[::ffff:224.0.0.1]:5000",
            "::ffff:255.255.255.255",
            "http://1.2.3.4",
            "1.2.3.4 5000",
            "\u{202E}1.2.3.4",
        ] {
            assert!(
                matches!(
                    parse_join_address(bad, PORT),
                    Err(AddressParseError::Invalid(_))
                ),
                "accepted {bad:?}"
            );
        }
        // A bare address with a zero default port has no usable port.
        assert!(parse_join_address("1.2.3.4", 0).is_err());

        // Overlong input is rejected and the echoed text is clean and short.
        let long = format!("{}1.2.3.4", " ".repeat(0) + &"9".repeat(120));
        match parse_join_address(&long, PORT) {
            Err(AddressParseError::Invalid(echo)) => assert!(echo.chars().count() <= 64),
            other => panic!("unexpected {other:?}"),
        }
        let padded_ok = format!("{}1.2.3.4{}", " ".repeat(200), " ".repeat(200));
        assert_eq!(
            parse_join_address(&padded_ok, PORT),
            Ok(v4(1, 2, 3, 4, PORT))
        );
        match parse_join_address("bad\u{1b}[2J\u{202E}name", PORT) {
            Err(AddressParseError::Invalid(echo)) => {
                assert_eq!(echo, "bad[2Jname");
            }
            other => panic!("unexpected {other:?}"),
        }
        let err = parse_join_address("nope", PORT).unwrap_err();
        assert_eq!(err.to_string(), "invalid socket address or IP: nope");
        assert_eq!(AddressParseError::Empty.to_string(), "empty address");
    }

    #[test]
    fn advertised_room_txt_roundtrips_through_table() {
        let fp = CertFingerprint([0xab; 32]);
        let room = AdvertisedRoom {
            protocol_major: yoink_proto::ProtocolVersion::V1.major,
            room_id: RoomId::from_hex(RID_A).unwrap(),
            room_name: "Ojas's room".to_owned(),
            host_name: "OJAS_PREDATOR".to_owned(),
            member_count: 3,
            host_fp_prefix: fp.prefix_hex(),
            port: PORT,
        };
        let txt = room.txt_properties();
        let keys: Vec<&str> = txt.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["v", "rid", "rn", "hn", "mc", "fp"]);

        let (clock, mut table) = fixture();
        clock.advance(Duration::from_millis(1234));
        assert!(table.upsert_raw_txt(
            &fullname("yoink-abababab-00112233"),
            &txt,
            &lan_ip(),
            room.port
        ));
        let found = table.rooms();
        assert_eq!(found.len(), 1);
        let got = &found[0];
        assert_eq!(got.protocol_major, room.protocol_major);
        assert_eq!(got.room_id, room.room_id);
        assert_eq!(got.room_name, room.room_name);
        assert_eq!(got.host_name, room.host_name);
        assert_eq!(got.member_count, room.member_count);
        assert_eq!(got.host_fp_prefix, "abababab");
        assert_eq!(got.addrs, vec![SocketAddr::new(lan_ip()[0], PORT)]);
        assert_eq!(got.last_seen_ms, 1234);

        // Names that need more than a TXT string's 255 bytes still fit, and
        // over-large member counts are clamped before advertising.
        let wide = AdvertisedRoom {
            room_name: "😀".repeat(100),
            host_name: "日本".repeat(100),
            member_count: 200,
            ..room.clone()
        };
        let txt = wide.txt_properties();
        for (key, value) in &txt {
            assert!(key.len() + 1 + value.len() <= 255, "{key} too long");
        }
        let (_clock, mut table) = fixture();
        assert!(table.upsert_raw_txt(&fullname("w"), &txt, &lan_ip(), PORT));
        let got = &table.rooms()[0];
        assert!(got.room_name.chars().all(|c| c == '😀'));
        assert!(!got.room_name.is_empty());
        assert_eq!(got.member_count, 5);
    }

    /// Real multicast on this machine. Not run in CI: needs a network
    /// interface with multicast and may be blocked by a firewall.
    #[test]
    #[ignore = "real multicast; run manually"]
    fn advertise_and_browse_on_this_machine() {
        use std::sync::mpsc;
        use std::time::Instant;

        /// Bounded wait for the advertisement to show up.
        const APPEAR_DEADLINE: Duration = Duration::from_secs(15);
        /// Bounded wait for it to go away after the advertiser stops.
        const DISAPPEAR_DEADLINE: Duration = Duration::from_secs(12);
        /// How long a live room must stay visible: past the expiry time
        /// and several refresh ticks.
        const STAY_WINDOW: Duration = Duration::from_secs(15);

        let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
        let table = Arc::new(Mutex::new(DiscoveryTable::new(clock)));
        let (tx, rx) = mpsc::channel::<()>();
        let browser = MdnsBrowser::start(
            Arc::clone(&table),
            Box::new(move || {
                let _ = tx.send(());
            }),
        )
        .unwrap();

        let room_id = RoomId(rand::random());
        let room = AdvertisedRoom {
            protocol_major: 1,
            room_id,
            room_name: "Discovery test".to_owned(),
            host_name: "TEST_PC".to_owned(),
            member_count: 1,
            host_fp_prefix: "0badf00d".to_owned(),
            port: 45_123,
        };
        let find = |id: RoomId| {
            lock_table(&table)
                .rooms()
                .into_iter()
                .find(|r| r.room_id == id)
        };
        // Waits, woken by `on_change`, until `want` holds for the room;
        // `None` if it never did within `deadline`.
        let wait_until = |id: RoomId,
                          want: &dyn Fn(Option<&DiscoveredRoom>) -> bool,
                          deadline: Duration|
         -> Option<Duration> {
            let start = Instant::now();
            loop {
                if want(find(id).as_ref()) {
                    return Some(start.elapsed());
                }
                let left = deadline.checked_sub(start.elapsed())?;
                let _ = rx.recv_timeout(left);
            }
        };
        let present = |r: Option<&DiscoveredRoom>| r.is_some();
        let absent = |r: Option<&DiscoveredRoom>| r.is_none();

        // 1. A graceful host: appears, stays, updates, says goodbye.
        let instance = format!("yoink-test-{}", room_id.short_hex());
        let mut advertiser = MdnsAdvertiser::start(&room, &instance).unwrap();
        let appeared = wait_until(room_id, &present, APPEAR_DEADLINE).expect("never appeared");
        eprintln!("appeared after {appeared:?}");
        let found = find(room_id).unwrap();
        assert_eq!(found.room_name, "Discovery test");
        assert_eq!(found.member_count, 1);
        assert!(!found.addrs.is_empty());
        eprintln!("addresses: {}", found.addrs.len());

        // It stays visible across several refresh ticks and well past the
        // expiry time, so the cache refresh keeps it alive.
        let flicker = wait_until(room_id, &absent, STAY_WINDOW);
        assert_eq!(flicker, None, "a live room disappeared");

        advertiser
            .update(&AdvertisedRoom {
                member_count: 2,
                ..room.clone()
            })
            .unwrap();
        let updated = wait_until(
            room_id,
            &|r: Option<&DiscoveredRoom>| r.is_some_and(|r| r.member_count == 2),
            APPEAR_DEADLINE,
        )
        .expect("update never seen");
        eprintln!("update seen after {updated:?}");

        drop(advertiser);
        let gone = wait_until(room_id, &absent, DISAPPEAR_DEADLINE).expect("never disappeared");
        eprintln!("graceful stop: disappeared after {gone:?}");

        // 2. A host that vanishes without a goodbye (crash, cable pulled):
        // its daemon stops using every interface, so nothing answers.
        let silent_id = RoomId(rand::random());
        let silent_room = AdvertisedRoom {
            room_id: silent_id,
            ..room.clone()
        };
        let silent = MdnsAdvertiser::start(
            &silent_room,
            &format!("yoink-test-{}", silent_id.short_hex()),
        )
        .unwrap();
        wait_until(silent_id, &present, APPEAR_DEADLINE).expect("silent host never appeared");
        silent
            .daemon
            .disable_interface(mdns_sd::IfKind::All)
            .unwrap();
        let gone = wait_until(silent_id, &absent, DISAPPEAR_DEADLINE)
            .expect("silent host never disappeared");
        eprintln!("silent stop: disappeared after {gone:?}");
        drop(silent);
        drop(browser);
    }
}
