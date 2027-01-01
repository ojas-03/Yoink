//! The settings screen: this device's name, sharing pause, tray
//! behaviour, mouse and keyboard sharing (the global allow-control
//! switch and the two hotkeys), and the paired devices with what each
//! may do.

use yoink_core::{
    Command, DevicePermissions, Hotkey, MapPlacement, Settings, Snapshot, StartState,
};
use yoink_proto::{DEFAULT_DEVICE_NAME, DeviceId};

use crate::display_name;

/// Keys as they stand on them: `"Ctrl+Alt+L"`. [`Hotkey::parse`] reads that too.
pub fn hotkey_text(hotkey: Hotkey) -> String {
    let text = hotkey.to_string();
    let keys = text.split('+').map(|key| {
        let (first, rest) = key.split_at_checked(1).unwrap_or((key, ""));
        first.to_uppercase() + rest
    });
    keys.collect::<Vec<_>>().join("+")
}

/// The label of the action that forgets a paired device.
const REMOVE_TRUSTED_DEVICE_LABEL: &str = "Forget this PC";

/// One thing a paired device may be allowed to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionKind {
    /// It may use this PC's mouse and keyboard.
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
            Self::Control => "It may use this PC's mouse and keyboard",
            Self::Clipboard => "Share the clipboard",
            Self::Files => "It may send files here",
            Self::Windows => "Windows may move between the two",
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
            Self::Panic => "Take back the mouse",
            Self::LockCursor => "Keep the cursor on this PC",
            Self::SendWindow => "Send the window in front",
        }
    }

    /// What the hotkey does, in plain words.
    pub fn hint(self) -> &'static str {
        match self {
            Self::Panic => "Brings the mouse and keyboard back to this PC at any time.",
            Self::LockCursor => "The cursor stops crossing to other PCs, until you press it again.",
            Self::SendWindow => "It goes to the other PC. Pressed there, it comes back.",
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
            .ok_or_else(|| "Press or type keys such as Ctrl+Alt+H.".to_owned())?;
        if !hotkey.is_usable() {
            return Err(
                "Use Ctrl, Alt or Win with one ordinary key, such as Ctrl+Alt+H.".to_owned(),
            );
        }
        let taken = |field: &Self| *field != self && field.current(settings) == hotkey;
        if let Some(field) = Self::ALL.into_iter().find(taken) {
            return Err(format!(
                "Those keys are already for \"{}\". Choose others.",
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
    /// The device, for [`yoink_core::Command::RemoveTrustedDevice`].
    pub device_id: DeviceId,
    /// Its display name.
    pub name: String,
    /// Its certificate fingerprint prefix.
    pub fp_prefix: String,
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
    /// The global switch (I9): paired devices may control this PC only
    /// while on, whatever their own permission says.
    pub allow_control: bool,
    /// Where the topology mini-map sits while a peer controls this PC
    /// (phase-3b §P3b-B).
    pub minimap_placement: MapPlacement,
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
            .map(|peer| TrustedDeviceRow {
                device_id: peer.device_id,
                name: display_name(&peer.name, DEFAULT_DEVICE_NAME),
                fp_prefix: peer.cert_fp.prefix_hex(),
                online: s
                    .roster
                    .iter()
                    .any(|m| m.device_id == peer.device_id && m.online),
                remove_label: REMOVE_TRUSTED_DEVICE_LABEL,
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
                    "Other PCs see this one as {device_name}. Leave it empty to use the computer name."
                )
            },
            |old| {
                format!(
                    "The other PCs still see {old}. They see {device_name} once this PC has connected again."
                )
            },
        );
        Self {
            device_name,
            device_name_note,
            allow_control: s.settings.allow_control,
            minimap_placement: s.settings.minimap_placement,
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

    use yoink_core::TrustedPeer;

    use super::*;
    use crate::test_support::{cert, device, member, snapshot};

    /// A room keeps the name a PC joined with. The page used to claim
    /// that the others see the new one right away.
    #[test]
    fn the_note_under_the_name_tells_what_others_see() {
        let mut s = snapshot();
        let note = |s: &Snapshot| SettingsViewModel::from_snapshot(s).device_name_note;
        let now = "Other PCs see this one as Desk PC. Leave it empty to use the computer name.";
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
                sharing_paused: false,
            })
            .to_vec();
        assert_eq!(note(&s), now);
        s.settings.device_name = "Studio".to_owned();
        assert_eq!(
            note(&s),
            "The other PCs still see Desk PC. They see Studio once this PC has connected again."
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
    fn it_lists_the_pcs_that_need_no_code() {
        let mut s = snapshot();
        assert_eq!(SettingsViewModel::from_snapshot(&s).trusted_devices, []);
        let peer = |n, name: &str| TrustedPeer {
            device_id: device(n),
            cert_fp: cert(n),
            name: name.to_owned(),
            paired_unix_secs: 0,
            remember_for_rooms: true,
        };
        s.trusted_peers = vec![peer(4, "Laptop"), peer(5, "Tablet")];
        s.roster = vec![member(4, "Laptop", false, true)];
        let known = SettingsViewModel::from_snapshot(&s).trusted_devices;
        let known: Vec<_> = known
            .iter()
            .map(|pc| {
                (
                    pc.device_id,
                    pc.name.as_str(),
                    pc.fp_prefix.as_str(),
                    pc.online,
                )
            })
            .collect();
        let laptop = (device(4), "Laptop", "04040404", true);
        let tablet = (device(5), "Tablet", "05050505", false);
        assert_eq!(known, [laptop, tablet]);
    }

    /// As they stand on the keys, and it can be typed in again just like that.
    #[test]
    fn keys_as_they_stand_on_them() {
        for (text, shown) in [
            ("ctrl+alt+shift+h", "Ctrl+Alt+Shift+H"),
            ("win+f3", "Win+F3"),
            ("ctrl+pageup", "Ctrl+Pageup"),
        ] {
            let hotkey = Hotkey::parse(text).unwrap();
            assert_eq!(hotkey_text(hotkey), shown);
            assert_eq!(Hotkey::parse(shown), Some(hotkey));
        }
    }

    #[test]
    fn allow_control_toggle_and_hotkey_fields() {
        let mut s = snapshot();
        let vm = SettingsViewModel::from_snapshot(&s);
        assert!(vm.allow_control);
        assert_eq!(vm.minimap_placement, MapPlacement::TopCentre);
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
        let unknown = "Press or type keys such as Ctrl+Alt+H.";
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
                    .contains("Ctrl, Alt or Win"),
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
                "Take back the mouse",
                "Keep the cursor on this PC",
                "Send the window in front"
            ]
        );
        assert!(HotkeyField::ALL.iter().all(|f| f.hint().ends_with('.')));
    }
}
