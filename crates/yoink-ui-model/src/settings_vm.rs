//! The settings screen: this device's name, sharing pause, tray
//! behaviour, and the paired devices with what each may do.

use yoink_core::{DevicePermissions, Snapshot};
use yoink_proto::{DEFAULT_DEVICE_NAME, DeviceId};

use crate::display_name;

/// The label of the action that forgets a paired device.
const REMOVE_TRUSTED_DEVICE_LABEL: &str = "Forget this device";

/// One thing a paired device may be allowed to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionKind {
    /// Control this PC's mouse and keyboard.
    Control,
    /// Share the clipboard.
    Clipboard,
    /// Send files.
    Files,
    /// Show this PC's windows.
    Windows,
}

impl PermissionKind {
    /// Every permission, in the order the settings screen lists them.
    pub const ALL: [Self; 4] = [Self::Control, Self::Clipboard, Self::Files, Self::Windows];

    /// The toggle's label, in plain words.
    pub fn label(self) -> &'static str {
        match self {
            Self::Control => "Control this PC's mouse and keyboard",
            Self::Clipboard => "Share the clipboard",
            Self::Files => "Send files to this PC",
            Self::Windows => "Show this PC's windows",
        }
    }

    /// Whether `perms` allows this.
    pub fn is_allowed(self, perms: &DevicePermissions) -> bool {
        match self {
            Self::Control => perms.allow_control,
            Self::Clipboard => perms.allow_clipboard,
            Self::Files => perms.allow_files,
            Self::Windows => perms.allow_windows,
        }
    }

    /// `perms` with this permission set to `allowed`, for
    /// [`yoink_core::Command::UpdateDevicePermissions`].
    pub fn with(self, perms: &DevicePermissions, allowed: bool) -> DevicePermissions {
        let mut updated = perms.clone();
        let field = match self {
            Self::Control => &mut updated.allow_control,
            Self::Clipboard => &mut updated.allow_clipboard,
            Self::Files => &mut updated.allow_files,
            Self::Windows => &mut updated.allow_windows,
        };
        *field = allowed;
        updated
    }
}

/// One permission switch on a paired device's row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionToggle {
    /// Which permission.
    pub kind: PermissionKind,
    /// Its label, in plain words.
    pub label: &'static str,
    /// Whether it is on.
    pub enabled: bool,
}

/// One paired device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedDeviceRow {
    /// The device, for [`yoink_core::Command::UpdateDevicePermissions`]
    /// and [`yoink_core::Command::RemoveTrustedDevice`].
    pub device_id: DeviceId,
    /// Its display name.
    pub name: String,
    /// Its certificate fingerprint prefix.
    pub fp_prefix: String,
    /// What it may do; everything unless the user narrowed it (owner
    /// decision, spec 4.6).
    pub permissions: DevicePermissions,
    /// One switch per [`PermissionKind::ALL`], in that order.
    pub toggles: Vec<PermissionToggle>,
    /// The label of the action that forgets the device.
    pub remove_label: &'static str,
}

/// Everything the settings screen shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsViewModel {
    /// The name other devices see.
    pub device_name: String,
    /// Nothing leaves this PC while set.
    pub sharing_paused: bool,
    /// Closing the window hides Yoink to the tray.
    pub close_to_tray: bool,
    /// Paired devices, in snapshot order.
    pub trusted_devices: Vec<TrustedDeviceRow>,
}

impl SettingsViewModel {
    /// Builds the settings screen from a snapshot.
    pub fn from_snapshot(s: &Snapshot) -> Self {
        let trusted_devices = s
            .trusted_peers
            .iter()
            .map(|peer| {
                let permissions = s
                    .settings
                    .per_device
                    .get(&peer.device_id)
                    .cloned()
                    .unwrap_or_default();
                let toggles = PermissionKind::ALL
                    .iter()
                    .map(|&kind| PermissionToggle {
                        kind,
                        label: kind.label(),
                        enabled: kind.is_allowed(&permissions),
                    })
                    .collect();
                TrustedDeviceRow {
                    device_id: peer.device_id,
                    name: display_name(&peer.name, DEFAULT_DEVICE_NAME),
                    fp_prefix: peer.cert_fp.prefix_hex(),
                    permissions,
                    toggles,
                    remove_label: REMOVE_TRUSTED_DEVICE_LABEL,
                }
            })
            .collect();
        Self {
            device_name: display_name(&s.settings.device_name, DEFAULT_DEVICE_NAME),
            sharing_paused: s.settings.sharing_paused,
            close_to_tray: s.settings.close_to_tray,
            trusted_devices,
        }
    }
}
