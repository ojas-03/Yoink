//! Test fakes: an in-memory transport, a fake platform implementing the
//! `yoink-platform` traits, and scripted input. Used to run several
//! simulated devices inside one test process.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod autostart;
pub mod clipboard;
pub mod clock;
pub mod displays;
pub mod drags;
pub mod input;
pub mod releases;
pub mod secret_store;
pub mod sim_net;
pub mod windows;

pub use autostart::FakeAutostart;
pub use clipboard::FakeClipboard;
pub use clock::FakeClock;
pub use displays::FakeDisplays;
pub use drags::FakeDrags;
pub use input::{
    CursorCall, FakeCursorPresenter, FakeForegroundState, FakeInput, FakeInputCapture,
    FakeInputHeartbeat, FakeInputInjector, FakeOverlay, FakeSessionEvents,
};
pub use releases::{FakeKey, FakeReleases};
pub use secret_store::MemSecretStore;
pub use sim_net::{SimNetwork, SimPacket};
pub use windows::{FakeAway, FakeStage, FakeWindows};

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-testkit";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
