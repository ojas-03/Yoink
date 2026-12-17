//! The Yoink engine: room state, control sessions, clipboard policy,
//! file transfers and stream management. Runs on Tokio and talks to the
//! UI only through the `CoreHandle` contract (spec 3.3). Depends on the
//! `yoink-platform` traits, never on `yoink-platform-windows`; the binary
//! wires the real implementations in.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod contract;

pub use contract::{
    Command, CoreHandle, DeviceInfo, Event, EventReceiver, RoomState, Settings, Snapshot,
};

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-core";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
