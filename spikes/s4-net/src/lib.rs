//! Spike S4: transport and discovery.
//!
//! Throwaway prototype answering the questions in `docs/IMPLEMENTATION_PLAN.md`
//! spike S4: self-signed certs + custom verifiers in quinn 0.11, QUIC datagram
//! behaviour, mDNS advertise/browse with `_yoink._udp.local`, and hostile TXT
//! record handling.
//!
//! This code is deliberately not production quality: it panics, it regenerates
//! certificates liberally, and it logs freely. Nothing here ships.

pub mod cert;
pub mod discovery;
pub mod node;
pub mod proto;
pub mod tls;

/// ALPN for the pairing exchange: accepts any certificate, records its
/// fingerprint (spec 3.6).
pub const ALPN_PAIR: &[u8] = b"yoink-pair/1";

/// ALPN for normal traffic: accepts only pinned fingerprints (spec 3.6).
pub const ALPN_YOINK: &[u8] = b"yoink/1";

/// Which ALPN protocol an endpoint speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Alpn {
    /// `yoink-pair/1`: accept any peer certificate.
    Pair,
    /// `yoink/1`: accept only pinned peer fingerprints.
    Yoink,
}

impl Alpn {
    /// The ALPN wire identifier for this protocol.
    pub fn wire(self) -> &'static [u8] {
        match self {
            Alpn::Pair => ALPN_PAIR,
            Alpn::Yoink => ALPN_YOINK,
        }
    }
}
