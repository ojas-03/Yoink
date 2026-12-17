//! View models that turn `yoink-core` snapshots and events into
//! renderable state. Holds no business logic and has no GPUI dependency,
//! so it can be tested without a window.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-ui-model";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
