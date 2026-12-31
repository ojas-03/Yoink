//! View models that turn `yoink-core` snapshots and events into
//! renderable state. Holds no business logic and has no GPUI dependency,
//! so it can be tested without a window.
//!
//! - [`rooms_vm`]: the rooms page (discovered and saved rooms, join by
//!   address) and the modal dialogs (pairing code, join approval,
//!   identity reset).
//! - [`roster_vm`]: notices in plain English.
//! - [`copies_vm`]: copies of files, in the copy window.
//! - [`windows_vm`]: windows that are shown on another PC, and the list to
//!   choose one from.
//! - [`workspace_vm`]: the header, and the workspace page but for the
//!   arrangement of the PCs.
//! - [`settings_vm`]: the settings screen (device name, sharing, mouse
//!   and keyboard control and hotkeys, paired devices and their
//!   permissions).
//! - [`update_vm`]: new versions of Yoink, on the settings page.
//! - [`editor_vm`]: the topology editor model — a pure state machine over
//!   a `yoink_layout::Layout` draft (nodes, viewport, hit testing,
//!   dragging, snapping).
//! - [`linear_editor`]: the screen layout page — up to five PCs in a
//!   row.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod copies_vm;
pub mod editor_vm;
pub mod linear_editor;
pub mod rooms_vm;
pub mod roster_vm;
pub mod settings_vm;
pub mod update_vm;
pub mod windows_vm;
pub mod workspace_vm;

pub use copies_vm::{CopyRow, copy_window_rows, is_copying};
pub use editor_vm::{
    BUTTON_BIT_LEFT, BUTTON_BIT_MIDDLE, DiagramRect, EditorInput, EditorKey, EditorMember,
    EditorModel, EditorOutput, EditorState, EditorView, HandleView, LinkPreview, LinkView,
    NODE_SCALE, NodeView, PointerButton, SNAP_DISTANCE, Selection, Vec2, ZOOM_MAX, ZOOM_MIN,
    layout_error_text,
};
pub use linear_editor::{
    DeviceRow, EndView, LinearEditor, LinearView, MonitorView, PairEnd, PairView, SLOT_COUNT,
    SaveState, SlotChoice, SlotView,
};
pub use rooms_vm::{
    ActiveModal, DiscoveredRoomRow, HomeViewModel, JOIN_CONSENT_WARNING, SavedRoomRow,
    active_modal_from_snapshot, format_pairing_code, prompts_for_pairing_code,
    validate_pairing_code,
};
pub use roster_vm::{NoticeBanner, Severity, notice_banners, notice_severity, render_notice_text};
pub use settings_vm::{
    HotkeyField, PermissionKind, PermissionToggle, SettingsViewModel, TrustedDeviceRow,
};
pub use update_vm::{UpdateAction, UpdateViewModel};
pub use windows_vm::{
    SharedWindowRow, WindowChoice, WindowPicker, shared_window_rows, window_targets,
};
pub use workspace_vm::{
    CursorHere, Handoff, HandoffKind, HandoffState, HeaderViewModel, PcViewModel, RoomCard, Tone,
    WorkspaceViewModel,
};
// `yoink-app` must not name `yoink-layout` (or `yoink-proto`): the types
// that go through its hands come from here.
pub use yoink_layout::{
    DeviceId, DiagramPoint, Direction, ErrorKind, LayoutError, MonitorId, Side,
};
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
