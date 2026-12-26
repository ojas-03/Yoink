//! Device identity, the trust store, mDNS discovery, SPAKE2 pairing and
//! the QUIC transport with its two ALPN protocols. Keystrokes, clipboard
//! contents, file contents and pairing codes must never appear in logs or
//! in `Debug` output produced by this crate (invariant I6).
#![forbid(unsafe_code)]
#![warn(missing_docs)]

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

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-net";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
