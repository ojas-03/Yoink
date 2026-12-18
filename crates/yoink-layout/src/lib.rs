//! Monitor geometry, links between device edges, layout validation and
//! edge-crossing resolution. Pure logic: no I/O, no OS calls, and no
//! dependency on any other Yoink crate.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod crossing;
pub mod suggest;
pub mod types;
pub mod validate;

pub use suggest::{AUTO_PLACE_GAP, suggest_links, suggest_position};
pub use types::{
    DeviceId, DiagramPoint, DiagramRect, DiagramSize, Direction, DisplayMap, EdgeRef, Layout, Link,
    LinkId, Monitor, MonitorId, PxPoint, PxRect, PxVector, Side, Span,
};
pub use validate::{ErrorKind, LayoutError, broken_links, is_valid, validate};

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-layout";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
