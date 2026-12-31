//! View models that turn `yoink-core` snapshots and events into
//! renderable state. Holds no business logic and has no GPUI dependency,
//! so it can be tested without a window.
//!
//! - [`rooms_vm`]: the ways to connect (PCs on the network, by address) and the
//!   modal dialogs (pairing code, letting a PC in, identity reset).
//! - [`roster_vm`]: notices in plain English.
//! - [`copies_vm`]: copies of files, in the copy window.
//! - [`windows_vm`]: windows that are shown on another PC, and the list to
//!   choose one from.
//! - [`pcs_vm`]: the top of the window, and the page of the PCs but for their
//!   order.
//! - [`settings_vm`]: the settings screen (device name, sharing, mouse
//!   and keyboard control and hotkeys, paired devices and their
//!   permissions).
//! - [`update_vm`]: new versions of Yoink, on the settings page.
//! - [`desk_vm`]: the PCs in a row, as they stand on the desk.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod copies_vm;
pub mod desk_vm;
pub mod pcs_vm;
pub mod rooms_vm;
pub mod roster_vm;
pub mod settings_vm;
pub mod update_vm;
pub mod windows_vm;

pub use copies_vm::{CopyRow, copy_window_rows, is_copying};
pub use desk_vm::{
    Crossing, Desk, DeskMember, DeskPc, DeskState, DeskView, EndView, LayoutChange, MonitorView,
    PairEnd,
};
pub use pcs_vm::{
    Activity, ActivityKind, ActivityState, Connection, CursorHere, HeaderAction, HeaderViewModel,
    PcViewModel, PcsViewModel, Tone,
};
pub use rooms_vm::{
    ActiveModal, ConnectViewModel, JOIN_CONSENT_WARNING, NearPc, active_modal_from_snapshot,
    format_pairing_code, prompts_for_pairing_code, validate_pairing_code,
};
pub use roster_vm::{NoticeBanner, Severity, notice_banners, notice_severity, render_notice_text};
pub use settings_vm::{
    HotkeyField, PermissionKind, PermissionToggle, SettingsViewModel, TrustedDeviceRow, hotkey_text,
};
pub use update_vm::{UpdateAction, UpdateViewModel};
pub use windows_vm::{
    SharedWindowRow, WindowChoice, WindowPicker, shared_window_rows, window_targets,
};
// `yoink-app` must not name `yoink-layout` (or `yoink-proto`): the types
// that go through its hands come from here.
pub use yoink_layout::{DeviceId, MonitorId, Side};
pub use yoink_proto::DeviceId as PeerId;

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-ui-model";

/// Cleans a name for display and caps it at
/// [`yoink_proto::MAX_NAME_CHARS`] characters. Names in the snapshot are
/// already sanitised by the engine; this repeats it so a view model never
/// shows an overlong or control-character name whatever its source.
/// Falls back to `fallback` when nothing is left.
pub(crate) fn display_name(raw: &str, fallback: &str) -> String {
    yoink_proto::sanitize_name_or_default(raw, fallback)
}

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
