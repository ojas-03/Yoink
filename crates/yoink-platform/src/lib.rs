//! Traits for everything OS-specific (displays, input, clipboard, drag
//! and drop, window catalogues, capture and proxy windows), plus the
//! shared input event types. Implementations live in
//! `yoink-platform-windows`; fakes for tests live in `yoink-testkit`.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod secret_store;
pub mod time;

pub use secret_store::{SecretStore, SecretStoreError};
pub use time::{Clock, SystemClock};

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-platform";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
