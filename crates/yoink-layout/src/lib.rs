//! Monitor geometry, links between device edges, layout validation and
//! edge-crossing resolution. Pure logic: no I/O, no OS calls, and no
//! dependency on any other Yoink crate.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-layout";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
