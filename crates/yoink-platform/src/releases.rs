//! Where new versions of Yoink are (phase 8, P5-R2).

use std::ops::ControlFlow;

/// The files of Yoink's releases.
pub trait Releases: Send + Sync {
    /// The file `name` of the release of the version `of`, or of the newest one. Not more
    /// than `limit` bytes. `progress` hears how many there are so far, and of how many,
    /// and may end it.
    fn get(
        &self,
        of: Option<&str>,
        name: &str,
        limit: u64,
        progress: &mut dyn FnMut(u64, Option<u64>) -> ControlFlow<()>,
    ) -> Result<Vec<u8>, GetError>;
}

/// Why a file of a release is not to be had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GetError {
    /// There is none.
    Missing,
    /// Nobody answers, or not to the end, or nobody wanted it any more.
    Unreachable,
    /// It is larger than it may be.
    TooLarge,
}
