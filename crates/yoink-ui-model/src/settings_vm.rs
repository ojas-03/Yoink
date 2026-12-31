//! The settings screen: this device's name, sharing pause, tray
//! behaviour, mouse and keyboard sharing (the global allow-control
//! switch and the two hotkeys), and the paired devices with what each
//! may do.

use yoink_core::{
    Command, DevicePermissions, Hotkey, MapPlacement, Settings, Snapshot, StartState,
};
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
    /// Show windows of either PC on the other.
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
            Self::Windows => "Show windows on each other's screen",
        }
    }

    /// The same with fewer words, beside the PC it is about.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Control => "Control mouse & keyboard",
            Self::Clipboard => "Share clipboard",
            Self::Files => "Send files to this PC",
            Self::Windows => "Show windows on each screen",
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

/// One of the hotkey text fields. The text is parsed by
/// [`Hotkey::parse`] (`ctrl+alt+shift+h`); text that does not parse, or
/// that would make a poor hotkey, shows an error and is not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyField {
    /// Takes control back to this PC at once (I2).
    Panic,
    /// Toggles keeping the cursor on this PC.
    LockCursor,
    /// Shows the window in front on the other PC, or sends it back.
    SendWindow,
}

impl HotkeyField {
    /// All fields, in the order the settings screen lists them.
    pub const ALL: [Self; 3] = [Self::Panic, Self::LockCursor, Self::SendWindow];

    /// The field's caption.
    pub fn label(self) -> &'static str {
        match self {
            Self::Panic => "Take back control",
            Self::LockCursor => "Keep the cursor on this PC",
            Self::SendWindow => "Send the window to the other PC",
        }
    }

    /// What the hotkey does, in plain words.
    pub fn hint(self) -> &'static str {
        match self {
            Self::Panic => "Press it at any time to bring the mouse and keyboard back to this PC.",
            Self::LockCursor => {
                "Press it to stop the cursor crossing to other PCs; press it again to unlock."
            }
            Self::SendWindow => {
                "Press it to send the window in front to the other PC; press it there to send it back."
            }
        }
    }

    /// The hotkey currently set for this field.
    pub fn current(self, settings: &Settings) -> Hotkey {
        match self {
            Self::Panic => settings.panic_hotkey,
            Self::LockCursor => settings.lock_cursor_hotkey,
            Self::SendWindow => settings.send_window_hotkey,
        }
    }

    /// Parses `text` for this field. `Err` is the message to show under
    /// the field. Besides parsing, the hotkey must pass
    /// [`Hotkey::is_usable`] — Ctrl, Alt or Win plus one ordinary key —
    /// and differ from the other hotkeys; the engine enforces the same.
    pub fn parse(self, text: &str, settings: &Settings) -> Result<Hotkey, String> {
        let hotkey = Hotkey::parse(text)
            .ok_or_else(|| "Type a key combination such as ctrl+alt+shift+h.".to_owned())?;
        if !hotkey.is_usable() {
            return Err(
                "Use ctrl, alt or win plus one ordinary key, such as ctrl+alt+shift+h.".to_owned(),
            );
        }
        let taken = |field: &Self| *field != self && field.current(settings) == hotkey;
        if let Some(field) = Self::ALL.into_iter().find(taken) {
            return Err(format!(
                "That's already the hotkey for \"{}\". Choose a different combination.",
                field.label()
            ));
        }
        Ok(hotkey)
    }

    /// The command that saves `hotkey` for this field.
    pub fn command(self, hotkey: Hotkey) -> Command {
        match self {
            Self::Panic => Command::SetPanicHotkey(hotkey),
            Self::LockCursor => Command::SetLockCursorHotkey(hotkey),
            Self::SendWindow => Command::SetSendWindowHotkey(hotkey),
        }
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
    /// It is in the room with this one now.
    pub online: bool,
    /// The label of the action that forgets the device.
    pub remove_label: &'static str,
}

/// Everything the settings screen shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsViewModel {
    /// This device's name.
    pub device_name: String,
    /// Who sees which name, for the text under the name field.
    pub device_name_note: String,
    /// Nothing leaves this PC while set.
    pub sharing_paused: bool,
    /// Closing the window hides Yoink to the tray.
    pub close_to_tray: bool,
    /// The global switch (I9): paired devices may control this PC only
    /// while on, whatever their own permission says.
    pub allow_control: bool,
    /// Where the topology mini-map sits while a peer controls this PC
    /// (phase-3b §P3b-B).
    pub minimap_placement: MapPlacement,
    /// The take-back-control hotkey as `ctrl+alt+shift+h`.
    pub panic_hotkey: String,
    /// The lock-cursor hotkey as `ctrl+alt+l`.
    pub lock_cursor_hotkey: String,
    /// The send-window hotkey as `ctrl+alt+w`.
    pub send_window_hotkey: String,
    /// Input capture and injection are unavailable in this (Remote
    /// Desktop) session.
    pub remote_session: bool,
    /// The "share my clipboard" toggle's state — on by default; a
    /// PC that switches it off neither offers nor applies.
    pub clipboard_sharing_on: bool,
    /// Whether windows that another PC shows leave the screen here.
    pub windows_leave: bool,
    /// Whether Windows starts Yoink.
    pub starts_with_windows: bool,
    /// Why that cannot be changed, if it cannot.
    pub start_blocked: Option<&'static str>,
    /// Others may use this PC right after that.
    pub open_after_start: bool,
    /// Paired devices, in snapshot order.
    pub trusted_devices: Vec<TrustedDeviceRow>,
}

/// Why Windows cannot start Yoink, in plain words.
fn start_blocked(state: StartState) -> Option<&'static str> {
    match state {
        StartState::On | StartState::Off => None,
        StartState::NotFromHere => Some(
            "Only an installed Yoink can start with Windows, and this copy runs from another folder. Put Yoink on this PC with its installer.",
        ),
        StartState::NotForThisUser => Some(
            "Yoink runs with somebody else's administrator rights here, so Windows can't start it for you.",
        ),
    }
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
                    online: s
                        .roster
                        .iter()
                        .any(|m| m.device_id == peer.device_id && m.online),
                    remove_label: REMOVE_TRUSTED_DEVICE_LABEL,
                }
            })
            .collect();
        let device_name = display_name(&s.settings.device_name, DEFAULT_DEVICE_NAME);
        // A room keeps the name this PC joined with.
        let in_room = s
            .roster
            .iter()
            .find(|m| m.device_id == s.this_device.id)
            .map(|m| display_name(&m.name, DEFAULT_DEVICE_NAME))
            .filter(|name| *name != device_name);
        let device_name_note = in_room.map_or_else(
            || {
                format!(
                    "Other PCs see this PC as \"{device_name}\". Leave it empty to use the computer name."
                )
            },
            |old| {
                format!(
                    "This room still shows this PC as \"{old}\". It shows \"{device_name}\" once you leave the room and join again."
                )
            },
        );
        Self {
            device_name,
            device_name_note,
            sharing_paused: s.settings.sharing_paused,
            close_to_tray: s.settings.close_to_tray,
            allow_control: s.settings.allow_control,
            minimap_placement: s.settings.minimap_placement,
            panic_hotkey: s.settings.panic_hotkey.to_string(),
            lock_cursor_hotkey: s.settings.lock_cursor_hotkey.to_string(),
            send_window_hotkey: s.settings.send_window_hotkey.to_string(),
            remote_session: s.remote_session,
            clipboard_sharing_on: s.settings.clipboard_sharing,
            windows_leave: s.settings.windows_leave,
            starts_with_windows: s.settings.start_with_windows == StartState::On,
            start_blocked: start_blocked(s.settings.start_with_windows),
            open_after_start: s.settings.open_after_start,
            trusted_devices,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::test_support::{cert, device, snapshot};

    /// A room keeps the name a PC joined with. The page used to claim
    /// that the others see the new one right away.
    #[test]
    fn the_note_under_the_name_tells_what_others_see() {
        let mut s = snapshot();
        let note = |s: &Snapshot| SettingsViewModel::from_snapshot(s).device_name_note;
        let now = "Other PCs see this PC as \"Desk PC\". Leave it empty to use the computer name.";
        assert_eq!(note(&s), now);

        s.roster = [(1, "Desk PC"), (2, "Laptop")]
            .map(|(n, name)| yoink_core::MemberInfo {
                device_id: device(n),
                cert_fp: cert(n),
                name: name.to_owned(),
                display_disambiguator: None,
                is_host: n == 2,
                online: true,
                addrs: Vec::new(),
                monitors: Vec::new(),
            })
            .to_vec();
        assert_eq!(note(&s), now);
        s.settings.device_name = "Studio".to_owned();
        assert_eq!(
            note(&s),
            "This room still shows this PC as \"Desk PC\". It shows \"Studio\" once you leave the room and join again."
        );
    }

    #[test]
    fn whether_windows_starts_yoink() {
        let mut s = snapshot();
        for (state, on, can) in [
            (StartState::On, true, true),
            (StartState::Off, false, true),
            (StartState::NotFromHere, false, false),
            (StartState::NotForThisUser, false, false),
        ] {
            s.settings.start_with_windows = state;
            let vm = SettingsViewModel::from_snapshot(&s);
            assert_eq!(vm.starts_with_windows, on);
            assert_eq!(vm.start_blocked.is_none(), can);
        }
    }

    #[test]
    fn allow_control_toggle_and_hotkey_fields() {
        let mut s = snapshot();
        let vm = SettingsViewModel::from_snapshot(&s);
        assert!(vm.allow_control);
        assert_eq!(vm.minimap_placement, MapPlacement::TopCentre);
        assert_eq!(vm.panic_hotkey, "ctrl+alt+shift+h");
        assert_eq!(vm.lock_cursor_hotkey, "ctrl+alt+l");
        assert!(!vm.remote_session);

        s.settings.allow_control = false;
        s.remote_session = true;
        let vm = SettingsViewModel::from_snapshot(&s);
        assert!(!vm.allow_control);
        assert!(vm.remote_session);

        // Each field shows its own current hotkey.
        assert_eq!(
            HotkeyField::Panic.current(&s.settings),
            Hotkey::DEFAULT_PANIC
        );
        assert_eq!(
            HotkeyField::LockCursor.current(&s.settings),
            Hotkey::DEFAULT_LOCK_CURSOR
        );

        assert!(vm.clipboard_sharing_on);
        s.settings.clipboard_sharing = false;
        let vm = SettingsViewModel::from_snapshot(&s);
        assert!(!vm.clipboard_sharing_on);

        // Valid text parses (case and spacing forgiven) into the command
        // to send.
        let parsed = HotkeyField::Panic
            .parse(" Ctrl + F12 ", &s.settings)
            .unwrap();
        assert_eq!(parsed.to_string(), "ctrl+f12");
        assert!(matches!(
            HotkeyField::Panic.command(parsed),
            Command::SetPanicHotkey(h) if h == parsed
        ));
        let lock = HotkeyField::LockCursor.parse("win+l", &s.settings).unwrap();
        assert!(matches!(
            HotkeyField::LockCursor.command(lock),
            Command::SetLockCursorHotkey(h) if h == lock
        ));
        // Re-saving the field's own current value is fine.
        assert_eq!(
            HotkeyField::Panic.parse("ctrl+alt+shift+h", &s.settings),
            Ok(Hotkey::DEFAULT_PANIC)
        );

        // Invalid text gets a message and no hotkey.
        let unknown = "Type a key combination such as ctrl+alt+shift+h.";
        for bad in ["", "ctrl+alt", "ctrl+banana", "ctrl+a+b", "hello"] {
            assert_eq!(
                HotkeyField::Panic.parse(bad, &s.settings).unwrap_err(),
                unknown,
                "{bad:?}"
            );
        }
        for bare in ["h", "shift+h", "f5"] {
            assert!(
                HotkeyField::LockCursor
                    .parse(bare, &s.settings)
                    .unwrap_err()
                    .contains("ctrl, alt or win"),
                "{bare:?}"
            );
        }
        // All hotkeys must differ, and the message says from which.
        for (field, text, other) in [
            (HotkeyField::Panic, "ctrl+alt+l", HotkeyField::LockCursor),
            (
                HotkeyField::LockCursor,
                "CTRL+ALT+SHIFT+H",
                HotkeyField::Panic,
            ),
            (
                HotkeyField::LockCursor,
                "ctrl+alt+w",
                HotkeyField::SendWindow,
            ),
            (
                HotkeyField::SendWindow,
                "ctrl+alt+l",
                HotkeyField::LockCursor,
            ),
        ] {
            let error = field.parse(text, &s.settings).unwrap_err();
            assert!(error.contains(other.label()), "{error}");
        }
        let window = Hotkey::parse("win+f3").unwrap();
        assert!(matches!(
            HotkeyField::SendWindow.command(window),
            Command::SetSendWindowHotkey(h) if h == window
        ));

        let labels: Vec<&str> = HotkeyField::ALL.iter().map(|f| f.label()).collect();
        assert_eq!(
            labels,
            [
                "Take back control",
                "Keep the cursor on this PC",
                "Send the window to the other PC"
            ]
        );
        assert!(HotkeyField::ALL.iter().all(|f| f.hint().ends_with('.')));
    }
}
