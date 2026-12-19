//! View models that turn `yoink-core` snapshots and events into
//! renderable state. Holds no business logic and has no GPUI dependency,
//! so it can be tested without a window.
//!
//! - [`rooms_vm`]: the home screen (discovered and saved rooms, join by
//!   address) and the modal dialogs (pairing code, join approval,
//!   identity reset).
//! - [`roster_vm`]: the room screen (status, pairing code, members) and
//!   plain-English notice text.
//! - [`settings_vm`]: the settings screen (device name, sharing, paired
//!   devices and their permissions).
//! - [`editor_vm`]: the topology editor model — a pure state machine over
//!   a `yoink_layout::Layout` draft (nodes, viewport, hit testing,
//!   dragging, snapping).
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod editor_vm;
pub mod rooms_vm;
pub mod roster_vm;
pub mod settings_vm;

pub use editor_vm::{
    BUTTON_BIT_LEFT, BUTTON_BIT_MIDDLE, DiagramRect, EditorInput, EditorKey, EditorMember,
    EditorModel, EditorOutput, EditorState, EditorView, HandleView, LinkPreview, LinkView,
    NODE_SCALE, NodeView, PointerButton, SNAP_DISTANCE, Selection, Vec2, ZOOM_MAX, ZOOM_MIN,
    layout_error_text,
};
pub use rooms_vm::{
    ActiveModal, DiscoveredRoomRow, HomeViewModel, JOIN_CONSENT_WARNING, SavedRoomRow, ScreenKind,
    active_modal_from_snapshot, format_pairing_code, prompts_for_pairing_code,
    validate_pairing_code,
};
// `yoink-app` must not name `yoink-layout` (or `yoink-proto`): the types
// the editor's paint data exposes come through here.
pub use roster_vm::{
    MemberRow, NoticeBanner, RoomScreenViewModel, Severity, notice_banners, notice_severity,
    render_notice_text,
};
pub use settings_vm::{PermissionKind, PermissionToggle, SettingsViewModel, TrustedDeviceRow};
pub use yoink_layout::{DeviceId, DiagramPoint, Direction, ErrorKind, LayoutError, MonitorId};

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
pub(crate) mod test_support {
    //! Hand-built snapshots for view-model tests.

    use std::collections::BTreeMap;

    use yoink_core::{DeviceInfo, RoomState, Settings, Snapshot};
    use yoink_proto::{CertFingerprint, DeviceId};

    /// A device id whose bytes are all `n`.
    pub(crate) fn device(n: u8) -> DeviceId {
        DeviceId([n; 32])
    }

    /// A certificate fingerprint whose bytes are all `n`.
    pub(crate) fn cert(n: u8) -> CertFingerprint {
        CertFingerprint([n; 32])
    }

    /// An idle snapshot for device 1 ("Desk PC", fingerprint 0x11...)
    /// listening on the default port, with nothing else in it.
    pub(crate) fn snapshot() -> Snapshot {
        Snapshot {
            this_device: DeviceInfo {
                id: device(1),
                fp_prefix: cert(0x11).prefix_hex(),
                name: "Desk PC".to_owned(),
            },
            identity_corrupted: false,
            room: RoomState::Idle,
            active_room_name: None,
            host_pairing_code: None,
            listen_port: Some(yoink_core::DEFAULT_PORT),
            discovered: Vec::new(),
            saved_rooms: Vec::new(),
            trusted_peers: Vec::new(),
            roster: Vec::new(),
            original_host: None,
            next_host: None,
            pending_joins: Vec::new(),
            notices: Vec::new(),
            layout: yoink_layout::Layout::default(),
            broken_links: Vec::new(),
            settings: Settings {
                device_name: "Desk PC".to_owned(),
                sharing_paused: false,
                close_to_tray: true,
                per_device: BTreeMap::new(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
