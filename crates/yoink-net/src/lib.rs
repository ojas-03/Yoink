//! Device identity, the trust store, mDNS discovery, SPAKE2 pairing and
//! the QUIC transport with its two ALPN protocols. Keystrokes, clipboard
//! contents, file contents and pairing codes must never appear in logs or
//! in `Debug` output produced by this crate (invariant I6).
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::net::{IpAddr, Ipv4Addr, UdpSocket};

mod congestion;
pub mod connector;
pub mod discovery;
pub mod endpoint;
pub mod identity;
pub mod liveness;
pub mod pairing;
pub mod tls;
pub mod trust;

pub use connector::{Direction, LinkRegistry, Offer, Redialer, RedialerHandle};
pub use endpoint::{
    AcceptedChannel, Alpn, ClipboardReceiver, ClipboardSender, ERR_DUPLICATE, InputReceiver,
    InputSender, PeerConnection, PinSet, TransferReceiver, TransferSender, TransportEndpoint,
    TransportError, WindowReceiver, WindowSender,
};
pub use liveness::{BackoffSchedule, dial_candidates_parallel, should_keep_outgoing_on_tie};

/// Where other PCs on the network reach this one, as far as Windows knows a way out: the
/// address that it would send from. Nothing is sent for that.
pub fn own_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    // An address from the ones for documentation (RFC 5737): nobody has it.
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    let own = socket.local_addr().ok()?.ip();
    (!own.is_unspecified() && !own.is_loopback()).then_some(own)
}

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-net";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
