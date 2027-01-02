//! Win32, COM and WinRT implementations of the `yoink-platform` traits.
//! This is one of the two crates allowed to contain `unsafe` code. Every
//! `unsafe` block needs a `// SAFETY:` comment, every OS handle is owned
//! by an RAII wrapper, and no panic may cross an FFI boundary (I5).
#![warn(missing_docs)]

mod autostart;
mod clipboard;
mod displays;
mod dpapi;
mod drag;
mod files;
mod icon;
mod input;
mod installed;
mod look;
mod releases;
mod showing;
mod single_instance;
mod tray;
mod user_rights;
mod window;

pub use autostart::{WinAutostart, protected_place, start_nobody};
pub use clipboard::WinClipboard;
pub use displays::WinDisplays;
pub use dpapi::DpapiSecretStore;
pub use drag::{FileDrop, WinFileDrags, take_drops};
pub use input::{
    WinCursorPresenter, WinForegroundState, WinInputCapture, WinInputHeartbeat, WinInputInjector,
    WinSessionEvents, input_devices,
};
pub use installed::{show_icon, show_version};
pub use look::accent_color;
pub use releases::GitHubReleases;
pub use showing::{
    Preview, WinAwayWindows, WinWindowCatalog, WinWindowStage, give_back_when_alone, icon_preview,
    thumbnail,
};
pub use single_instance::{
    Asked, SingleInstance, SingleInstanceError, acquire_single_instance, ask_to_quit,
};
pub use tray::{TrayError, TrayEvent, TrayIcon};
pub use user_rights::WinUserRights;
pub use window::{
    WindowError, WindowPlace, dress_own_window, fit_own_window, hide_own_window, show_own_window,
    take_no_drops, yield_foreground,
};

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-platform-windows";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
