//! Frame types, encoder and decoder traits, and the codec
//! implementations for window streaming. This is one of the two crates
//! allowed to contain `unsafe` code; every `unsafe` block needs a
//! `// SAFETY:` comment.
#![warn(missing_docs)]

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-media";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
