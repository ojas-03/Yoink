//! Transport liveness (spec 3.6): reconnect backoff, the duplicate
//! connection tie-breaker and parallel dialing of several candidate
//! addresses.
//!
//! Keep-alives every [`KEEP_ALIVE_INTERVAL`] and the [`IDLE_TIMEOUT`] are
//! set on every connection by the endpoint's transport configuration, so a
//! lost peer surfaces as a closed connection within five seconds. This
//! module decides what happens next: when to dial again
//! ([`BackoffSchedule`]), which of two simultaneous connections survives
//! ([`should_keep_outgoing_on_tie`]) and how to reach a device that
//! advertises several addresses, some of them unreachable
//! ([`dial_candidates_parallel`]).

use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

use yoink_proto::{CertFingerprint, DeviceId};

use crate::endpoint::{Alpn, PeerConnection, TransportEndpoint, TransportError};
pub use crate::endpoint::{IDLE_TIMEOUT, KEEP_ALIVE_INTERVAL};

/// First reconnect delay (spec 3.6): short enough that a brief network
/// blip heals unnoticed.
pub const BACKOFF_INITIAL_MS: u64 = 250;

/// Longest reconnect delay (spec 3.6): a device that comes back is found
/// within eight seconds without flooding the network while it is away.
pub const BACKOFF_MAX_MS: u64 = 8_000;

/// Jitter values are permille of the upper half of the delay; larger
/// values are clamped to this.
const JITTER_PERMILLE_MAX: u16 = 1000;

/// Delay between starting one candidate address and the next when the
/// first has not failed yet (happy-eyeballs style). Long enough that a
/// reachable LAN address normally completes its handshake first, so we
/// rarely open spare connections; short enough that an unreachable
/// virtual adapter delays the real address only slightly.
pub const CANDIDATE_STAGGER: Duration = Duration::from_millis(150);

/// Most candidate addresses tried per dial: the most one roster member
/// may advertise, so a peer cannot make us open unbounded handshakes.
pub const MAX_DIAL_CANDIDATES: usize = yoink_proto::MAX_MEMBER_ADDRS;

/// Exponential reconnect backoff from [`BACKOFF_INITIAL_MS`] to
/// [`BACKOFF_MAX_MS`] with jitter (spec 3.6).
///
/// For the `n`-th delay since the last [`reset`](Self::reset) (`n`
/// starting at 0):
///
/// ```text
/// base  = min(BACKOFF_INITIAL_MS * 2^n, BACKOFF_MAX_MS)
/// delay = base/2 + (base/2) * min(jitter_permille, 1000) / 1000
/// ```
///
/// so the delay lies in `[base/2, base]`: 250, 500, 1000, 2000, 4000,
/// 8000, 8000, ... ms at full jitter. The randomness spreads the redials
/// of several devices that lost the same network at the same moment.
#[derive(Debug, Clone, Default)]
pub struct BackoffSchedule {
    /// Delays handed out since the last reset; saturates.
    attempt: u32,
}

impl BackoffSchedule {
    /// A schedule whose next delay is based on [`BACKOFF_INITIAL_MS`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts again from [`BACKOFF_INITIAL_MS`], after a success.
    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    /// The next delay in milliseconds, then advances the schedule.
    /// `jitter_permille` above 1000 counts as 1000; production code passes
    /// [`random_jitter_permille`].
    pub fn next_delay_ms(&mut self, jitter_permille: u16) -> u64 {
        // 2^attempt, saturating; `checked_shl` only fails at 64 and above.
        let base = 1u64
            .checked_shl(self.attempt)
            .map_or(u64::MAX, |factor| BACKOFF_INITIAL_MS.saturating_mul(factor))
            .min(BACKOFF_MAX_MS);
        let half = base / 2;
        let jitter = u64::from(jitter_permille.min(JITTER_PERMILLE_MAX));
        // `half` is at most 4000, so neither operation can overflow.
        let delay = half + half * jitter / u64::from(JITTER_PERMILLE_MAX);
        self.attempt = self.attempt.saturating_add(1);
        delay
    }
}

/// A uniformly random jitter in `0..=1000` permille for
/// [`BackoffSchedule::next_delay_ms`]. The modulo bias is negligible and
/// harmless for spreading redials.
pub fn random_jitter_permille() -> u16 {
    rand::random::<u16>() % (JITTER_PERMILLE_MAX + 1)
}

/// The duplicate-connection tie-breaker (spec 3.6 dual dialing). When two
/// devices dial each other at the same time, both keep the connection
/// dialed by the smaller [`DeviceId`] (byte order): `true` iff `local`
/// should keep its outgoing connection, which is exactly when
/// `local < remote`. For two different ids exactly one side gets `true`,
/// so both sides keep the same physical connection; equal ids get
/// `false`.
pub fn should_keep_outgoing_on_tie(local: &DeviceId, remote: &DeviceId) -> bool {
    local < remote
}

/// One in-flight dial to one candidate address.
type Attempt<'a> =
    Pin<Box<dyn Future<Output = Result<PeerConnection, TransportError>> + Send + 'a>>;

/// What woke the candidate dialer.
enum DialEvent {
    /// The attempt at this index finished.
    Done(usize, Result<PeerConnection, TransportError>),
    /// The stagger timer fired: time to start the next candidate.
    Stagger,
}

/// The error for an attempt that ran out of time.
fn attempt_timed_out() -> TransportError {
    TransportError::Connection(quinn::ConnectionError::TimedOut)
}

/// Whether `e` is only a timeout, which says less than a refusal.
fn is_timeout(e: &TransportError) -> bool {
    matches!(
        e,
        TransportError::Connection(quinn::ConnectionError::TimedOut)
    )
}

/// Keeps the most informative failure: the latest one, except that a
/// timeout never hides an earlier, more specific error.
fn record_failure(last: &mut Option<TransportError>, e: TransportError) {
    if is_timeout(&e) && last.as_ref().is_some_and(|l| !is_timeout(l)) {
        return;
    }
    *last = Some(e);
}

/// The first [`MAX_DIAL_CANDIDATES`] distinct addresses of `addrs`, in
/// order.
fn distinct_candidates(addrs: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = Vec::with_capacity(addrs.len().min(MAX_DIAL_CANDIDATES));
    for addr in addrs {
        if out.len() == MAX_DIAL_CANDIDATES {
            break;
        }
        if !out.contains(addr) {
            out.push(*addr);
        }
    }
    out
}

/// One bounded dial to `addr`.
fn start_attempt(
    endpoint: &TransportEndpoint,
    addr: SocketAddr,
    alpn: Alpn,
    expected_fp: Option<CertFingerprint>,
    per_attempt_timeout: Duration,
) -> Attempt<'_> {
    Box::pin(async move {
        tokio::time::timeout(per_attempt_timeout, endpoint.dial(addr, alpn, expected_fp))
            .await
            .unwrap_or_else(|_| Err(attempt_timed_out()))
    })
}

/// Dials a device that advertises several addresses (spec 3.6), happy
/// eyeballs style: the first candidate starts at once and each next one
/// after [`CANDIDATE_STAGGER`], or as soon as an attempt fails. The first
/// completed handshake wins and every other attempt is cancelled by
/// dropping it, which closes its connection (so at most one connection is
/// handed out). In quinn 0.11, a `Connecting` and the `Connection` it
/// becomes hold a `ConnectionRef` whose count starts at 0; the spawned
/// driver holds the only counted clone. Dropping the last user handle
/// therefore sees a count of 1 and calls `implicit_close` (close code 0)
/// whether or not the handshake had finished. The test
/// `dropped_dial_attempt_closes_the_half_open_connection_on_the_peer`
/// checks this.
///
/// Duplicate addresses are tried once and at most
/// [`MAX_DIAL_CANDIDATES`] are tried. Each attempt is bounded by
/// `per_attempt_timeout`. An empty list is
/// [`TransportError::NoCandidates`]; if every attempt fails, the most
/// informative error is returned (a refusal beats a timeout).
pub async fn dial_candidates_parallel(
    endpoint: &TransportEndpoint,
    addrs: &[SocketAddr],
    alpn: Alpn,
    expected_fp: Option<CertFingerprint>,
    per_attempt_timeout: Duration,
) -> Result<PeerConnection, TransportError> {
    let mut pending = distinct_candidates(addrs).into_iter();
    let mut in_flight: Vec<Attempt<'_>> = Vec::with_capacity(pending.len());
    let mut last_err: Option<TransportError> = None;
    let stagger = tokio::time::sleep(CANDIDATE_STAGGER);
    tokio::pin!(stagger);

    let Some(first) = pending.next() else {
        return Err(TransportError::NoCandidates);
    };
    in_flight.push(start_attempt(
        endpoint,
        first,
        alpn,
        expected_fp,
        per_attempt_timeout,
    ));

    loop {
        let event = poll_fn(|cx| {
            for (i, attempt) in in_flight.iter_mut().enumerate() {
                if let Poll::Ready(result) = attempt.as_mut().poll(cx) {
                    return Poll::Ready(DialEvent::Done(i, result));
                }
            }
            if pending.len() > 0 && stagger.as_mut().poll(cx).is_ready() {
                return Poll::Ready(DialEvent::Stagger);
            }
            Poll::Pending
        })
        .await;

        match event {
            DialEvent::Done(_, Ok(conn)) => {
                // Cancels the other attempts: dropping each boxed attempt
                // drops its last user `ConnectionRef`, and quinn closes the
                // connection with code 0 (see the function docs).
                drop(in_flight);
                return Ok(conn);
            }
            DialEvent::Done(i, Err(e)) => {
                drop(in_flight.swap_remove(i));
                record_failure(&mut last_err, e);
            }
            DialEvent::Stagger => {}
        }
        // A failure or the stagger timer: start the next candidate.
        if let Some(addr) = pending.next() {
            in_flight.push(start_attempt(
                endpoint,
                addr,
                alpn,
                expected_fp,
                per_attempt_timeout,
            ));
            stagger
                .as_mut()
                .reset(tokio::time::Instant::now() + CANDIDATE_STAGGER);
        }
        if in_flight.is_empty() {
            return Err(last_err.unwrap_or(TransportError::NoCandidates));
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Loopback endpoints shared by the liveness and connector tests.
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::future::Future;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use yoink_proto::{CertFingerprint, DeviceId};
    use yoink_testkit::FakeClock;

    use crate::endpoint::{PinSet, TransportEndpoint};
    use crate::identity::DeviceIdentity;

    /// Guard against a hang; never used for timing or synchronisation.
    pub(crate) const GUARD: Duration = Duration::from_secs(15);

    /// Awaits `f`, failing the test if it hangs past [`GUARD`].
    pub(crate) async fn guard<F: Future>(f: F) -> F::Output {
        tokio::time::timeout(GUARD, f)
            .await
            .expect("operation hung past the test guard")
    }

    /// An ephemeral loopback address.
    pub(crate) fn loopback() -> SocketAddr {
        "127.0.0.1:0".parse().unwrap()
    }

    /// One endpoint with its identity and pins.
    pub(crate) struct Node {
        pub(crate) id: DeviceIdentity,
        pub(crate) pins: PinSet,
        pub(crate) ep: Arc<TransportEndpoint>,
    }

    impl Node {
        /// A fresh identity on a fresh loopback port.
        pub(crate) fn new() -> Self {
            let id = DeviceIdentity::generate(&FakeClock::new(1_700_000_000)).unwrap();
            let pins = PinSet::new();
            let ep = Arc::new(TransportEndpoint::bind(loopback(), &id, pins.clone()).unwrap());
            Self { id, pins, ep }
        }

        /// A second endpoint with the same identity and pins on a new port,
        /// as after a host address change.
        pub(crate) fn rebind(&self) -> Arc<TransportEndpoint> {
            Arc::new(TransportEndpoint::bind(loopback(), &self.id, self.pins.clone()).unwrap())
        }

        pub(crate) fn addr(&self) -> SocketAddr {
            self.ep.local_addr().unwrap()
        }

        pub(crate) fn fp(&self) -> CertFingerprint {
            self.id.cert_fingerprint()
        }

        pub(crate) fn device_id(&self) -> DeviceId {
            self.id.device_id()
        }
    }

    /// Two nodes that have pinned each other for `yoink/1`.
    pub(crate) fn mutually_pinned() -> (Node, Node) {
        let a = Node::new();
        let b = Node::new();
        a.pins.insert(b.fp());
        b.pins.insert(a.fp());
        (a, b)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::time::{Duration, Instant};

    use yoink_proto::DeviceId;

    use super::test_support::{guard, mutually_pinned};
    use super::*;
    use crate::connector::{Direction, LinkRegistry, Offer};
    use crate::endpoint::{Alpn, ERR_DUPLICATE, PeerConnection, TransportError};

    #[test]
    fn backoff_schedule_grows_250ms_to_8s_cap_and_resets() {
        const BASES: [u64; 7] = [250, 500, 1000, 2000, 4000, 8000, 8000];
        let mut b = BackoffSchedule::new();
        for base in BASES {
            assert_eq!(b.next_delay_ms(1000), base);
        }
        b.reset();
        for base in BASES {
            assert_eq!(b.next_delay_ms(0), base / 2);
        }
        b.reset();
        assert_eq!(b.next_delay_ms(1000), BACKOFF_INITIAL_MS);
        // Out-of-range jitter is clamped to 1000 permille.
        b.reset();
        assert_eq!(b.next_delay_ms(u16::MAX), BACKOFF_INITIAL_MS);
        // Halfway: 125 + 125 * 500 / 1000, rounded down.
        b.reset();
        assert_eq!(b.next_delay_ms(500), 187);
        // No overflow however many attempts fail; the cap holds.
        for _ in 0..100 {
            let d = b.next_delay_ms(1000);
            assert!(d <= BACKOFF_MAX_MS);
        }
        assert_eq!(b.next_delay_ms(1000), BACKOFF_MAX_MS);
        assert_eq!(b.next_delay_ms(0), BACKOFF_MAX_MS / 2);
        assert_eq!(BackoffSchedule::default().next_delay_ms(1000), 250);
    }

    #[test]
    fn duplicate_connection_tie_breaker_is_symmetric_and_deterministic() {
        for _ in 0..1000 {
            let a = DeviceId(rand::random());
            let b = DeviceId(rand::random());
            if a == b {
                continue;
            }
            let ab = should_keep_outgoing_on_tie(&a, &b);
            let ba = should_keep_outgoing_on_tie(&b, &a);
            assert!(ab ^ ba, "exactly one side keeps its outgoing connection");
            assert_eq!(ab, should_keep_outgoing_on_tie(&a, &b));
            assert_eq!(ab, a < b);
        }
        let small = DeviceId([0; 32]);
        let big = DeviceId([1; 32]);
        assert!(should_keep_outgoing_on_tie(&small, &big));
        assert!(!should_keep_outgoing_on_tie(&big, &small));
        assert!(!should_keep_outgoing_on_tie(&small, &small));
    }

    #[tokio::test]
    async fn dial_candidates_succeeds_when_first_addr_is_unreachable_blackhole() {
        let (a, b) = mutually_pinned();
        // Bound but never read: packets vanish and nothing ever answers.
        let hole = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let hole_addr = hole.local_addr().unwrap();
        let per_attempt = Duration::from_secs(10);

        let start = Instant::now();
        let addrs = [hole_addr, b.addr()];
        let (dialed, accepted) = guard(async {
            tokio::join!(
                dial_candidates_parallel(&a.ep, &addrs, Alpn::Yoink, Some(b.fp()), per_attempt),
                b.ep.accept()
            )
        })
        .await;
        let elapsed = start.elapsed();
        let conn = dialed.unwrap();
        assert!(
            elapsed < per_attempt / 2,
            "the black hole must not delay the real address: {elapsed:?}"
        );
        assert_eq!(conn.peer_device_id, b.device_id());
        assert_eq!(conn.remote_addr, b.addr());
        assert_eq!(
            accepted.unwrap().unwrap().peer_device_id,
            a.device_id(),
            "the server saw the same dialer"
        );

        // No candidates is a typed error.
        let none = dial_candidates_parallel(&a.ep, &[], Alpn::Yoink, Some(b.fp()), per_attempt);
        assert!(matches!(
            guard(none).await,
            Err(TransportError::NoCandidates)
        ));

        // Every candidate unreachable: an error once each attempt timed out.
        let hole2 = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let holes = [hole_addr, hole2.local_addr().unwrap()];
        let short = Duration::from_millis(300);
        let all_fail = dial_candidates_parallel(&a.ep, &holes, Alpn::Yoink, Some(b.fp()), short);
        assert!(matches!(
            guard(all_fail).await,
            Err(TransportError::Connection(quinn::ConnectionError::TimedOut))
        ));
    }

    /// How the server saw a dropped dial attempt end: an explicit close
    /// with code 0 (quinn's implicit close), well before the idle timeout,
    /// never `TimedOut`.
    async fn assert_closed_by_drop(server_side: &PeerConnection, since: Instant) {
        match guard(server_side.closed()).await {
            quinn::ConnectionError::ApplicationClosed(close) => {
                assert_eq!(close.error_code.into_inner(), 0, "implicit close code");
            }
            other => panic!("expected an application close, got {other:?}"),
        }
        assert!(since.elapsed() < IDLE_TIMEOUT, "closed, not idled out");
    }

    #[tokio::test]
    async fn dropped_dial_attempt_closes_the_half_open_connection_on_the_peer() {
        // A dial future polled once (so the handshake has started) and
        // then never again: quinn's driver task finishes the handshake in
        // the background and the server accepts. Dropping the still
        // pending future must close the connection.
        let (a, b) = mutually_pinned();
        // Boxed so `drop` really drops the future (a `tokio::pin!` binding
        // is only a reference).
        let mut dial = Box::pin(a.ep.dial(b.addr(), Alpn::Yoink, Some(b.fp())));
        tokio::select! {
            biased;
            _ = &mut dial => panic!("a handshake cannot finish on the first poll"),
            () = std::future::ready(()) => {}
        }
        let server_side = guard(b.ep.accept()).await.unwrap().unwrap();
        assert_eq!(server_side.peer_device_id, a.device_id());
        let dropped_at = Instant::now();
        drop(dial);
        assert_closed_by_drop(&server_side, dropped_at).await;

        // A dial that completed but whose connection is never used, as
        // when another candidate won the race.
        let (dialed, accepted) = guard(async {
            tokio::join!(
                a.ep.dial(b.addr(), Alpn::Yoink, Some(b.fp())),
                b.ep.accept()
            )
        })
        .await;
        let server_side = accepted.unwrap().unwrap();
        let dropped_at = Instant::now();
        drop(dialed.unwrap());
        assert_closed_by_drop(&server_side, dropped_at).await;
    }

    /// Feeds one connection into a registry and closes whatever loses, as
    /// the engine will.
    fn feed(
        reg: &mut LinkRegistry,
        conn: &PeerConnection,
        direction: Direction,
        losers: &mut Vec<PeerConnection>,
    ) {
        match reg.offer(conn.clone(), direction) {
            Offer::Accepted { replaced: None } => {}
            Offer::Accepted {
                replaced: Some(old),
            } => {
                old.close(ERR_DUPLICATE, b"duplicate");
                losers.push(old);
            }
            Offer::Rejected => {
                conn.close(ERR_DUPLICATE, b"duplicate");
                losers.push(conn.clone());
            }
        }
    }

    #[tokio::test]
    async fn dual_dial_resolves_to_single_canonical_connection() {
        // Both feeding orders on side A; side B always uses the other one.
        for a_outgoing_first in [true, false] {
            let (a, b) = mutually_pinned();
            let (a_out, b_out, a_in, b_in) = guard(async {
                tokio::join!(
                    a.ep.dial(b.addr(), Alpn::Yoink, Some(b.fp())),
                    b.ep.dial(a.addr(), Alpn::Yoink, Some(a.fp())),
                    a.ep.accept(),
                    b.ep.accept()
                )
            })
            .await;
            let (a_out, b_out) = (a_out.unwrap(), b_out.unwrap());
            let (a_in, b_in) = (a_in.unwrap().unwrap(), b_in.unwrap().unwrap());

            let mut reg_a = LinkRegistry::new(a.device_id());
            let mut reg_b = LinkRegistry::new(b.device_id());
            let (mut lost_a, mut lost_b) = (Vec::new(), Vec::new());
            if a_outgoing_first {
                feed(&mut reg_a, &a_out, Direction::Outgoing, &mut lost_a);
                feed(&mut reg_a, &a_in, Direction::Incoming, &mut lost_a);
                feed(&mut reg_b, &b_in, Direction::Incoming, &mut lost_b);
                feed(&mut reg_b, &b_out, Direction::Outgoing, &mut lost_b);
            } else {
                feed(&mut reg_a, &a_in, Direction::Incoming, &mut lost_a);
                feed(&mut reg_a, &a_out, Direction::Outgoing, &mut lost_a);
                feed(&mut reg_b, &b_out, Direction::Outgoing, &mut lost_b);
                feed(&mut reg_b, &b_in, Direction::Incoming, &mut lost_b);
            }
            assert_eq!(lost_a.len(), 1);
            assert_eq!(lost_b.len(), 1);

            let kept_a = reg_a.get(&b.device_id()).unwrap().clone();
            let kept_b = reg_b.get(&a.device_id()).unwrap().clone();
            // The connection dialed by the smaller id survives on both sides.
            let (want_a, want_b) = if a.device_id() < b.device_id() {
                (&a_out, &b_in)
            } else {
                (&a_in, &b_out)
            };
            assert_eq!(kept_a.stable_id(), want_a.stable_id());
            assert_eq!(kept_b.stable_id(), want_b.stable_id());
            assert_ne!(lost_a[0].stable_id(), kept_a.stable_id());
            assert_ne!(lost_b[0].stable_id(), kept_b.stable_id());

            // Both kept handles are one physical connection: a datagram
            // sent on one arrives on the other, both ways.
            kept_a.send_datagram(b"probe-a").unwrap();
            assert_eq!(guard(kept_b.read_datagram()).await.unwrap(), b"probe-a");
            kept_b.send_datagram(b"probe-b").unwrap();
            assert_eq!(guard(kept_a.read_datagram()).await.unwrap(), b"probe-b");

            // The loser is closed on both sides; the winner stays open.
            guard(lost_a[0].closed()).await;
            guard(lost_b[0].closed()).await;
            assert!(kept_a.close_reason().is_none());
            assert!(kept_b.close_reason().is_none());
        }
    }
}
