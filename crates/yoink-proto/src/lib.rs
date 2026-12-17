//! Wire types, framing, versioning and protocol limits for Yoink.
//! Pure serialisation logic: this crate performs no I/O and depends on no
//! other Yoink crate. It must never allocate before checking a length
//! against the protocol limits (invariant I8).
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod ids;

pub use ids::{Capabilities, CertFingerprint, DeviceId, ProtocolVersion, RoomId};

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-proto";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
