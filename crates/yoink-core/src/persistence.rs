//! The settings file (`config.toml`) and the saved rooms file
//! (`rooms.json`), spec 3.9. Both are written atomically and versioned.
//! Disk is untrusted input (I8): files are size-bounded and checked
//! against the limits below on load. A file that cannot be used is moved
//! aside, defaults are returned and the caller tells the user, using the
//! path in [`LoadOutcome::quarantined_corrupt`]. File contents are never
//! logged (I6).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use toml::{Table, Value};
use yoink_platform::{
    AppPaths, CaptureConfig, Clock, Hotkey, MapPlacement, PersistenceError, WidgetPlace,
    atomic_write, quarantine_corrupt_file, read_bounded,
};
use yoink_proto::{
    CertFingerprint, DeviceId, MAX_SUCCESSION_CANDIDATES, RoomId, WireLayout, check_layout,
};

/// The `config.toml` format version this build writes. Older versions are
/// migrated on load; newer ones are treated as corrupt.
pub const SETTINGS_SCHEMA_VERSION: u32 = 1;

/// The `rooms.json` format version this build reads and writes.
pub const ROOMS_SCHEMA_VERSION: u32 = 1;

/// The `layouts.json` format version this build reads and writes.
pub const LAYOUTS_SCHEMA_VERSION: u32 = 1;

/// The largest settings or rooms file that is read. Both are a few KiB at
/// the limits below; the cap stops a damaged or planted file from making
/// the app allocate without bound (I8 applied to disk input).
pub const MAX_PERSISTED_FILE_BYTES: u64 = 1024 * 1024;

/// The most saved rooms kept. Mirrors the wire limit in `yoink-proto`.
pub const MAX_SAVED_ROOMS: usize = 64;

/// The most per-device permission entries kept. Mirrors the wire limit in
/// `yoink-proto`.
pub const MAX_PER_DEVICE_ENTRIES: usize = 256;

/// The most remembered addresses per saved room. Mirrors the wire limit in
/// `yoink-proto`.
pub const MAX_SAVED_ADDRS: usize = 16;

/// The longest device, host or room name kept, in characters. Mirrors the
/// wire limit in `yoink-proto`.
pub const MAX_PERSISTED_NAME_CHARS: usize = 64;

/// The version key at the top of both files.
const SCHEMA_VERSION_KEY: &str = "schema_version";

/// What this device lets one peer do. Missing fields take the defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevicePermissions {
    /// The peer may control this device's mouse and keyboard.
    pub allow_control: bool,
    /// Clipboard contents are shared with the peer.
    pub allow_clipboard: bool,
    /// The peer may send files.
    pub allow_files: bool,
    /// The peer may stream this device's windows.
    pub allow_windows: bool,
}

/// Everything allowed: the user consents when joining a room (spec 4.6)
/// and can narrow it per device afterwards.
impl Default for DevicePermissions {
    fn default() -> Self {
        Self {
            allow_control: true,
            allow_clipboard: true,
            allow_files: true,
            allow_windows: true,
        }
    }
}

/// A [`WidgetPlace`] in the settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "WidgetPlace")]
struct WidgetPlaceFields {
    right: bool,
    x: i32,
    bottom: bool,
    y: i32,
}

/// The same as a value of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SavedPlace(#[serde(with = "WidgetPlaceFields")] pub WidgetPlace);

/// The contents of `config.toml`, apart from its `schema_version`.
/// Missing fields take the defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedSettings {
    /// The name shown to peers; `None` means the computer name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    /// All sharing is paused.
    pub sharing_paused: bool,
    /// Closing the main window hides it to the tray instead of quitting.
    pub close_to_tray: bool,
    /// The global master switch (I9): peers may control this device's
    /// input only while it is on. Default on.
    pub allow_control: bool,
    /// Others may use this PC as soon as Windows has started Yoink, though nobody here
    /// has said so since then. Off at first.
    pub open_after_start: bool,
    /// The panic hotkey (I2), in `ctrl+alt+shift+h` text form.
    pub panic_hotkey: Hotkey,
    /// The lock-cursor hotkey, in the same text form.
    pub lock_cursor_hotkey: Hotkey,
    /// The send-window hotkey, in the same text form.
    pub send_window_hotkey: Hotkey,
    /// Whether a window that another PC shows leaves the screen of this one.
    pub windows_leave: bool,
    /// Where the user has put the widgets of those windows, if he has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub widgets: Option<SavedPlace>,
    /// Where the topology mini-map sits while this device is controlled
    /// (phase-3b §P3b-B): top centre, or left middle.
    pub minimap_placement: MapPlacement,
    /// Permissions per peer, keyed by the peer's `DeviceId` in lowercase
    /// hex.
    pub per_device: BTreeMap<String, DevicePermissions>,
    /// Clipboard sharing on/off (phase-4). Default on; the Settings
    /// Clipboard card can switch it off.
    pub clipboard_sharing: bool,
}

impl Default for PersistedSettings {
    fn default() -> Self {
        Self {
            device_name: None,
            sharing_paused: false,
            // Spec 3.1: closing the window hides Yoink to the tray.
            close_to_tray: true,
            // I9's master switch defaults on; narrowing is per-device.
            allow_control: true,
            open_after_start: false,
            panic_hotkey: Hotkey::DEFAULT_PANIC,
            lock_cursor_hotkey: Hotkey::DEFAULT_LOCK_CURSOR,
            send_window_hotkey: Hotkey::DEFAULT_SEND_WINDOW,
            windows_leave: true,
            widgets: None,
            minimap_placement: MapPlacement::TopCentre,
            per_device: BTreeMap::new(),
            clipboard_sharing: true,
        }
    }
}

/// A device in a saved room's host chain that is tried when the recorded
/// host does not answer (ADR 0009 §1.9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedHost {
    /// The device's id.
    pub device_id: DeviceId,
    /// The certificate the room proved for it.
    pub cert_fp: CertFingerprint,
    /// Its display name.
    pub name: String,
    /// Where it was last reached, most recent first.
    pub last_addrs: Vec<SocketAddr>,
}

/// A room this device joined before and can rejoin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedRoom {
    /// The room's id.
    pub room_id: RoomId,
    /// The room's display name.
    pub room_name: String,
    /// The hosting device.
    pub host_device_id: DeviceId,
    /// The host certificate pinned when the room was joined.
    pub host_cert_fp: CertFingerprint,
    /// The host's display name.
    pub host_name: String,
    /// Where the host was last reached, most recent first.
    pub last_addrs: Vec<SocketAddr>,
    /// This device goes back into the room by itself (ADR 0025).
    pub auto_rejoin: bool,
    /// The room's host chain after the recorded host, tried in order on a
    /// saved-room join (ADR 0009 §1.9). Files written before reclaim have
    /// no key; they load as an empty list.
    #[serde(default)]
    pub fallback_hosts: Vec<SavedHost>,
    /// This device has made the room. It opens it again when nobody else has
    /// it any more (ADR 0025). Older files do not say so.
    #[serde(default)]
    pub made_here: bool,
}

/// The on-disk shape of `layouts.json` (spec 3.9, decision 1.5): the
/// host's last accepted layout in its wire form, which already derives
/// serde, wrapped with the schema version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedLayout {
    /// The file format version; [`LAYOUTS_SCHEMA_VERSION`] when written.
    pub schema_version: u32,
    /// The layout in wire form.
    pub layout: WireLayout,
}

/// The result of loading a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadOutcome<T> {
    /// What was loaded, or the defaults.
    pub value: T,
    /// Where an unusable file was moved to. The caller must tell the user.
    pub quarantined_corrupt: Option<PathBuf>,
}

/// A step that turns settings version N into version N + 1.
type Migration = fn(Table) -> Result<Table, &'static str>;

/// `SETTINGS_MIGRATIONS[n]` migrates settings version `n` to `n + 1`. The
/// array length ties the chain to [`SETTINGS_SCHEMA_VERSION`]: raising the
/// version without adding a step does not compile.
const SETTINGS_MIGRATIONS: [Migration; SETTINGS_SCHEMA_VERSION as usize] = [migrate_v0_to_v1];

/// Version 0 is the format from before versioning: no `schema_version`,
/// optional `device_name`, `sharing_paused` and `close_to_tray`, and no
/// per-device table. Those fields are kept; anything else is dropped.
fn migrate_v0_to_v1(mut v0: Table) -> Result<Table, &'static str> {
    if v0.contains_key("per_device") {
        return Err("an unversioned settings file has per-device entries");
    }
    let mut v1 = Table::new();
    for key in ["device_name", "sharing_paused", "close_to_tray"] {
        if let Some(value) = v0.remove(key) {
            v1.insert(key.to_string(), value);
        }
    }
    Ok(v1)
}

/// Loads `config.toml`. An older format is migrated in memory only; the
/// file keeps its old format until the next [`save_settings`]. A missing
/// file gives the defaults. An unusable file is quarantined and gives the
/// defaults. Other I/O failures are returned.
pub fn load_settings(
    paths: &AppPaths,
    clock: &dyn Clock,
) -> Result<LoadOutcome<PersistedSettings>, PersistenceError> {
    load_file(&paths.config_toml(), clock, parse_settings)
}

/// Writes `config.toml` atomically in the current format, creating the
/// config directory if needed. Values over the limits are refused with
/// [`PersistenceError::Serialize`] and nothing is written.
pub fn save_settings(paths: &AppPaths, s: &PersistedSettings) -> Result<(), PersistenceError> {
    validate_settings(s).map_err(|reason| PersistenceError::Serialize(reason.to_string()))?;
    let body = toml::to_string(s)
        .map_err(|_| PersistenceError::Serialize("settings could not be encoded".into()))?;
    // A root key before everything else is always valid TOML.
    let text = format!("{SCHEMA_VERSION_KEY} = {SETTINGS_SCHEMA_VERSION}\n{body}");
    atomic_write(&paths.config_toml(), text.as_bytes())
}

/// Loads `rooms.json`, with the same outcomes as [`load_settings`].
pub fn load_saved_rooms(
    paths: &AppPaths,
    clock: &dyn Clock,
) -> Result<LoadOutcome<Vec<SavedRoom>>, PersistenceError> {
    load_file(&paths.rooms_json(), clock, parse_rooms)
}

/// Writes `rooms.json` atomically, creating the config directory if
/// needed. Values over the limits are refused with
/// [`PersistenceError::Serialize`] and nothing is written.
pub fn save_saved_rooms(paths: &AppPaths, rooms: &[SavedRoom]) -> Result<(), PersistenceError> {
    /// The on-disk shape of `rooms.json`.
    #[derive(Serialize)]
    struct RoomsFile<'a> {
        schema_version: u32,
        rooms: &'a [SavedRoom],
    }

    validate_rooms(rooms).map_err(|reason| PersistenceError::Serialize(reason.to_string()))?;
    let file = RoomsFile {
        schema_version: ROOMS_SCHEMA_VERSION,
        rooms,
    };
    let bytes = serde_json::to_vec_pretty(&file)
        .map_err(|_| PersistenceError::Serialize("saved rooms could not be encoded".into()))?;
    atomic_write(&paths.rooms_json(), &bytes)
}

/// Loads `layouts.json`, with the same outcomes as [`load_saved_rooms`].
/// `None` means no usable layout is stored: a missing file, or one moved
/// aside as corrupt. The wire bounds are re-checked on load (I8 on disk
/// input).
pub fn load_layout(
    paths: &AppPaths,
    clock: &dyn Clock,
) -> Result<LoadOutcome<Option<WireLayout>>, PersistenceError> {
    load_file(&paths.layouts_json(), clock, parse_layout)
}

/// Writes `layouts.json` atomically, creating the config directory if
/// needed. A layout over the wire bounds is refused with
/// [`PersistenceError::Serialize`] and nothing is written.
pub fn save_layout(paths: &AppPaths, layout: &WireLayout) -> Result<(), PersistenceError> {
    check_layout(layout).map_err(|e| {
        PersistenceError::Serialize(format!("the layout is over the wire bounds: {e}"))
    })?;
    let file = PersistedLayout {
        schema_version: LAYOUTS_SCHEMA_VERSION,
        layout: layout.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&file)
        .map_err(|_| PersistenceError::Serialize("the layout could not be encoded".into()))?;
    atomic_write(&paths.layouts_json(), &bytes)
}

/// Reads `path` and parses it with `parse`, which returns a short reason
/// (never file content) when the file is unusable.
fn load_file<T: Default>(
    path: &Path,
    clock: &dyn Clock,
    parse: impl FnOnce(&[u8]) -> Result<T, &'static str>,
) -> Result<LoadOutcome<T>, PersistenceError> {
    let parsed = match read_bounded(path, MAX_PERSISTED_FILE_BYTES) {
        Ok(None) => Ok(T::default()),
        Ok(Some(bytes)) => parse(&bytes),
        Err(PersistenceError::TooLarge { .. }) => Err("over the size limit"),
        Err(e) => return Err(e),
    };
    match parsed {
        Ok(value) => Ok(LoadOutcome {
            value,
            quarantined_corrupt: None,
        }),
        Err(reason) => {
            let moved = quarantine_corrupt_file(path, clock.unix_secs())?;
            tracing::warn!(
                moved_to = %moved.display(),
                reason,
                "unusable file moved aside; using defaults"
            );
            Ok(LoadOutcome {
                value: T::default(),
                quarantined_corrupt: Some(moved),
            })
        }
    }
}

/// Parses, migrates and checks the bytes of `config.toml`. Error messages
/// from the parser are dropped: they quote the file.
fn parse_settings(bytes: &[u8]) -> Result<PersistedSettings, &'static str> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8")?;
    let mut table: Table = toml::from_str(text).map_err(|_| "not valid TOML")?;
    let version = match table.remove(SCHEMA_VERSION_KEY) {
        None => 0,
        Some(Value::Integer(v)) => u32::try_from(v).map_err(|_| "invalid schema version")?,
        Some(_) => return Err("invalid schema version"),
    };
    if version > SETTINGS_SCHEMA_VERSION {
        return Err("schema version from a newer Yoink");
    }
    for step in SETTINGS_MIGRATIONS.iter().skip(version as usize) {
        table = step(table)?;
    }
    let mut settings: PersistedSettings = Value::Table(table)
        .try_into()
        .map_err(|_| "wrong field types")?;
    validate_settings(&settings)?;
    // I2: a hand-edited or older file must not leave the panic hotkey
    // unreachable; only the hotkeys reset, the rest of the file stands.
    let hotkeys = CaptureConfig {
        panic_hotkey: settings.panic_hotkey,
        lock_cursor_hotkey: settings.lock_cursor_hotkey,
        send_window_hotkey: settings.send_window_hotkey,
    };
    if !hotkeys.is_usable() {
        tracing::warn!("saved hotkeys cannot work; using others");
        let hotkeys = hotkeys.repaired();
        settings.panic_hotkey = hotkeys.panic_hotkey;
        settings.lock_cursor_hotkey = hotkeys.lock_cursor_hotkey;
        settings.send_window_hotkey = hotkeys.send_window_hotkey;
    }
    Ok(settings)
}

/// Parses and checks the bytes of `rooms.json`.
fn parse_rooms(bytes: &[u8]) -> Result<Vec<SavedRoom>, &'static str> {
    /// The on-disk shape of `rooms.json`.
    #[derive(Deserialize)]
    struct RoomsFile {
        rooms: Vec<SavedRoom>,
    }

    let json: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| "not valid JSON")?;
    match json.get(SCHEMA_VERSION_KEY).map(serde_json::Value::as_u64) {
        Some(Some(v)) if v == u64::from(ROOMS_SCHEMA_VERSION) => {}
        Some(Some(v)) if v > u64::from(ROOMS_SCHEMA_VERSION) => {
            return Err("schema version from a newer Yoink");
        }
        _ => return Err("missing or invalid schema version"),
    }
    let file: RoomsFile = serde_json::from_value(json).map_err(|_| "wrong field types")?;
    validate_rooms(&file.rooms)?;
    Ok(file.rooms)
}

/// Parses and checks the bytes of `layouts.json`, with the same
/// version handling as `rooms.json`.
fn parse_layout(bytes: &[u8]) -> Result<Option<WireLayout>, &'static str> {
    let json: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| "not valid JSON")?;
    match json.get(SCHEMA_VERSION_KEY).map(serde_json::Value::as_u64) {
        Some(Some(v)) if v == u64::from(LAYOUTS_SCHEMA_VERSION) => {}
        Some(Some(v)) if v > u64::from(LAYOUTS_SCHEMA_VERSION) => {
            return Err("schema version from a newer Yoink");
        }
        _ => return Err("missing or invalid schema version"),
    }
    let file: PersistedLayout = serde_json::from_value(json).map_err(|_| "wrong field types")?;
    check_layout(&file.layout).map_err(|_| "over the layout wire bounds")?;
    Ok(Some(file.layout))
}

/// Whether `name` is over [`MAX_PERSISTED_NAME_CHARS`] characters.
fn name_too_long(name: &str) -> bool {
    name.chars().count() > MAX_PERSISTED_NAME_CHARS
}

/// Checks the settings limits; the error names the broken limit.
fn validate_settings(s: &PersistedSettings) -> Result<(), &'static str> {
    if s.device_name.as_deref().is_some_and(name_too_long) {
        return Err("device name is too long");
    }
    if s.per_device.len() > MAX_PER_DEVICE_ENTRIES {
        return Err("too many per-device entries");
    }
    if s.per_device.keys().any(|k| DeviceId::from_hex(k).is_none()) {
        return Err("a per-device key is not a device id");
    }
    Ok(())
}

/// Checks the saved rooms limits; the error names the broken limit.
fn validate_rooms(rooms: &[SavedRoom]) -> Result<(), &'static str> {
    if rooms.len() > MAX_SAVED_ROOMS {
        return Err("too many saved rooms");
    }
    for room in rooms {
        if room.last_addrs.len() > MAX_SAVED_ADDRS {
            return Err("too many addresses for a saved room");
        }
        if name_too_long(&room.room_name) || name_too_long(&room.host_name) {
            return Err("a room or host name is too long");
        }
        if room.fallback_hosts.len() > MAX_SUCCESSION_CANDIDATES {
            return Err("too many fallback hosts for a saved room");
        }
        for host in &room.fallback_hosts {
            if host.last_addrs.len() > MAX_SAVED_ADDRS {
                return Err("too many addresses for a fallback host");
            }
            if name_too_long(&host.name) {
                return Err("a fallback host name is too long");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use yoink_testkit::FakeClock;

    /// The wall-clock time every test clock starts at.
    const NOW: u64 = 1_700_000_000;

    /// Distinguishes test directories created by one test process.
    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A fresh directory under the system temp dir, removed on drop.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("yoink-test-{}-{n}-{label}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        /// Paths rooted here; the config dir does not exist yet.
        fn app_paths(&self) -> AppPaths {
            AppPaths::with_root(self.0.join("config"), self.0.join("local"))
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The names of every entry in `dir`, sorted.
    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn device_hex(n: u8) -> String {
        DeviceId([n; 32]).to_hex()
    }

    fn sample_room(n: u8) -> SavedRoom {
        SavedRoom {
            room_id: RoomId([n; 16]),
            room_name: format!("Desk {n}"),
            host_device_id: DeviceId([n; 32]),
            host_cert_fp: CertFingerprint([n ^ 0xff; 32]),
            host_name: "OJAS_PREDATOR".to_string(),
            last_addrs: vec![
                "192.168.1.20:47100".parse().unwrap(),
                "[2001:db8::1]:47100".parse().unwrap(),
            ],
            auto_rejoin: true,
            made_here: true,
            fallback_hosts: vec![SavedHost {
                device_id: DeviceId([n.wrapping_add(1); 32]),
                cert_fp: CertFingerprint([n ^ 0x0f; 32]),
                name: "OJAS_LAPTOP".to_string(),
                last_addrs: vec!["192.168.1.21:47100".parse().unwrap()],
            }],
        }
    }

    fn sample_settings() -> PersistedSettings {
        let mut settings = PersistedSettings {
            device_name: Some("OJAS_PREDATOR".to_string()),
            sharing_paused: true,
            close_to_tray: false,
            ..PersistedSettings::default()
        };
        settings
            .per_device
            .insert(device_hex(1), DevicePermissions::default());
        settings.per_device.insert(
            device_hex(2),
            DevicePermissions {
                allow_control: false,
                allow_clipboard: true,
                allow_files: false,
                allow_windows: true,
            },
        );
        settings
    }

    /// Writes `bytes` to `path`, creating its directory.
    fn plant(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// Asserts `outcome` is the defaults with `path` quarantined at `NOW`
    /// holding exactly `original`.
    fn assert_quarantined<T: PartialEq + std::fmt::Debug + Default>(
        outcome: LoadOutcome<T>,
        path: &Path,
        original: &[u8],
    ) {
        assert_eq!(outcome.value, T::default());
        let moved = outcome.quarantined_corrupt.expect("file was quarantined");
        let mut expected = path.as_os_str().to_os_string();
        expected.push(format!(".corrupt.{NOW}"));
        assert_eq!(moved, PathBuf::from(expected));
        assert_eq!(fs::read(&moved).unwrap(), original);
        assert!(!path.exists());
        fs::remove_file(moved).unwrap();
    }

    fn rooms_json_with(rooms: &serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({ "schema_version": 1, "rooms": rooms })).unwrap()
    }

    #[test]
    fn missing_files_return_defaults_without_quarantine() {
        let dir = TestDir::new("missing");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);

        let settings = load_settings(&paths, &clock).unwrap();
        assert_eq!(settings.value, PersistedSettings::default());
        assert_eq!(settings.quarantined_corrupt, None);
        let rooms = load_saved_rooms(&paths, &clock).unwrap();
        assert!(rooms.value.is_empty());
        assert_eq!(rooms.quarantined_corrupt, None);
        // Loading creates nothing.
        assert!(!paths.config_dir.exists());

        let defaults = PersistedSettings::default();
        assert_eq!(defaults.device_name, None);
        assert!(!defaults.sharing_paused);
        assert!(defaults.close_to_tray);
        assert!(defaults.per_device.is_empty());
        let perms = DevicePermissions::default();
        assert!(perms.allow_control && perms.allow_clipboard);
        assert!(perms.allow_files && perms.allow_windows);
    }

    #[test]
    fn settings_and_saved_rooms_roundtrip_atomically() {
        let dir = TestDir::new("roundtrip");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);
        let settings = sample_settings();
        let rooms = vec![sample_room(1), sample_room(2)];

        // The config dir is created on first save.
        save_settings(&paths, &settings).unwrap();
        save_saved_rooms(&paths, &rooms).unwrap();
        assert_eq!(entries(&paths.config_dir), ["config.toml", "rooms.json"]);

        let toml_text = fs::read_to_string(paths.config_toml()).unwrap();
        assert!(toml_text.contains("schema_version = 1"));
        assert!(toml_text.contains(&device_hex(2)));
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(paths.rooms_json()).unwrap()).unwrap();
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["rooms"][0]["last_addrs"][1], "[2001:db8::1]:47100");

        let loaded = load_settings(&paths, &clock).unwrap();
        assert_eq!(loaded.value, settings);
        assert_eq!(loaded.quarantined_corrupt, None);
        let loaded = load_saved_rooms(&paths, &clock).unwrap();
        assert_eq!(loaded.value, rooms);
        assert_eq!(loaded.quarantined_corrupt, None);

        // Overwriting replaces the content and leaves no temp files.
        let changed = PersistedSettings {
            device_name: None,
            ..settings
        };
        save_settings(&paths, &changed).unwrap();
        save_saved_rooms(&paths, &[]).unwrap();
        assert_eq!(load_settings(&paths, &clock).unwrap().value, changed);
        assert!(load_saved_rooms(&paths, &clock).unwrap().value.is_empty());
        assert_eq!(entries(&paths.config_dir), ["config.toml", "rooms.json"]);
    }

    #[test]
    fn saved_room_fallback_hosts_roundtrip_and_bounds() {
        let dir = TestDir::new("fallbacks");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);

        // The list round-trips exactly (ADR 0009 §1.9).
        save_saved_rooms(&paths, &[sample_room(1)]).unwrap();
        let loaded = load_saved_rooms(&paths, &clock).unwrap();
        assert_eq!(loaded.value, vec![sample_room(1)]);
        assert_eq!(loaded.quarantined_corrupt, None);
        assert_eq!(loaded.value[0].fallback_hosts.len(), 1);

        // Over-limit fallback data quarantines the file on load.
        let mut room = serde_json::to_value(sample_room(1)).unwrap();
        let host = room["fallback_hosts"][0].clone();
        room["fallback_hosts"] = (0..=MAX_SUCCESSION_CANDIDATES)
            .map(|_| host.clone())
            .collect();
        let mut addrs = serde_json::to_value(sample_room(1)).unwrap();
        addrs["fallback_hosts"][0]["last_addrs"] = (0..=MAX_SAVED_ADDRS)
            .map(|port| serde_json::json!(format!("10.0.0.2:{}", 2000 + port)))
            .collect();
        let mut name = serde_json::to_value(sample_room(1)).unwrap();
        name["fallback_hosts"][0]["name"] = "h".repeat(MAX_PERSISTED_NAME_CHARS + 1).into();
        for rooms in [room, addrs, name] {
            let bad = rooms_json_with(&serde_json::json!([rooms]));
            plant(&paths.rooms_json(), &bad);
            assert_quarantined(
                load_saved_rooms(&paths, &clock).unwrap(),
                &paths.rooms_json(),
                &bad,
            );
        }
        // And is refused on save without writing.
        let mut over = sample_room(1);
        over.fallback_hosts = vec![over.fallback_hosts[0].clone(); MAX_SUCCESSION_CANDIDATES + 1];
        assert!(matches!(
            save_saved_rooms(&paths, &[over]),
            Err(PersistenceError::Serialize(_))
        ));
    }

    #[test]
    fn rooms_json_without_fallback_hosts_loads() {
        let dir = TestDir::new("no-fallbacks");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);

        // A file written before fallback hosts existed has no key; it
        // loads with an empty list (ADR 0009 §1.9, schema stays v1).
        let mut room = serde_json::to_value(sample_room(1)).unwrap();
        room.as_object_mut().unwrap().remove("fallback_hosts");
        plant(
            &paths.rooms_json(),
            &rooms_json_with(&serde_json::json!([room])),
        );
        let loaded = load_saved_rooms(&paths, &clock).unwrap();
        assert_eq!(loaded.quarantined_corrupt, None);
        assert_eq!(loaded.value.len(), 1);
        assert!(loaded.value[0].fallback_hosts.is_empty());
        assert_eq!(loaded.value[0].room_name, "Desk 1");
    }

    #[test]
    fn v0_legacy_settings_migrates_to_v1_preserving_fields() {
        let dir = TestDir::new("migrate");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);
        let legacy =
            "device_name = \"OJAS_PREDATOR\"\nsharing_paused = true\nclose_to_tray = false\n";
        plant(&paths.config_toml(), legacy.as_bytes());

        let loaded = load_settings(&paths, &clock).unwrap();
        assert_eq!(loaded.quarantined_corrupt, None);
        assert_eq!(
            loaded.value,
            PersistedSettings {
                device_name: Some("OJAS_PREDATOR".to_string()),
                sharing_paused: true,
                close_to_tray: false,
                per_device: BTreeMap::new(),
                ..PersistedSettings::default()
            }
        );
        // Load does not rewrite the file; the next save writes v1.
        assert_eq!(fs::read_to_string(paths.config_toml()).unwrap(), legacy);

        // Missing v0 fields take the defaults.
        plant(&paths.config_toml(), b"sharing_paused = true\n");
        let loaded = load_settings(&paths, &clock).unwrap();
        assert_eq!(
            loaded.value,
            PersistedSettings {
                sharing_paused: true,
                ..PersistedSettings::default()
            }
        );
        // An empty v0 file is all defaults.
        plant(&paths.config_toml(), b"");
        let loaded = load_settings(&paths, &clock).unwrap();
        assert_eq!(loaded.value, PersistedSettings::default());
        assert_eq!(loaded.quarantined_corrupt, None);

        // A v0 file with a wrongly typed field is corrupt.
        let bad = b"sharing_paused = \"yes\"\n";
        plant(&paths.config_toml(), bad);
        assert_quarantined(
            load_settings(&paths, &clock).unwrap(),
            &paths.config_toml(),
            bad,
        );
    }

    #[test]
    fn settings_without_input_fields_load_defaults() {
        let dir = TestDir::new("input-defaults");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);

        // A config.toml written before phase 3 has no input fields; the
        // serde defaults fill them (the master switch on, I2's panic
        // hotkey, the lock-cursor hotkey).
        let old = b"schema_version = 1\ndevice_name = \"OJAS_PREDATOR\"\nsharing_paused = true\nclose_to_tray = false\n";
        plant(&paths.config_toml(), old);
        let loaded = load_settings(&paths, &clock).unwrap();
        assert_eq!(loaded.quarantined_corrupt, None);
        assert_eq!(
            loaded.value,
            PersistedSettings {
                device_name: Some("OJAS_PREDATOR".to_string()),
                sharing_paused: true,
                close_to_tray: false,
                ..PersistedSettings::default()
            }
        );
        assert!(loaded.value.allow_control);
        assert_eq!(
            loaded.value.panic_hotkey,
            Hotkey {
                ctrl: true,
                alt: true,
                shift: true,
                win: false,
                vk: 0x48, // 'h'
            }
        );
        assert_eq!(loaded.value.panic_hotkey.to_string(), "ctrl+alt+shift+h");
        assert_eq!(loaded.value.lock_cursor_hotkey.to_string(), "ctrl+alt+l");
        assert_eq!(loaded.value.send_window_hotkey.to_string(), "ctrl+alt+w");

        // An override parses through the same `ctrl+alt+shift+h` form. What
        // only an older build knew, such as a size limit, is ignored.
        plant(
            &paths.config_toml(),
            b"schema_version = 1\nallow_control = false\nclipboard_max_bytes = 4194304\npanic_hotkey = \"ctrl+shift+f9\"\nlock_cursor_hotkey = \"win+f2\"\n",
        );
        let loaded = load_settings(&paths, &clock).unwrap();
        assert_eq!(loaded.quarantined_corrupt, None);
        assert!(!loaded.value.allow_control);
        assert_eq!(loaded.value.panic_hotkey.to_string(), "ctrl+shift+f9");
        assert_eq!(loaded.value.lock_cursor_hotkey.to_string(), "win+f2");

        // And the values round-trip through save.
        save_settings(&paths, &loaded.value).unwrap();
        assert_eq!(load_settings(&paths, &clock).unwrap().value, loaded.value);

        // A user of an older build has chosen what is the default for windows
        // now. He keeps it, and windows get another one.
        plant(
            &paths.config_toml(),
            b"schema_version = 1
panic_hotkey = \"ctrl+shift+f9\"
lock_cursor_hotkey = \"ctrl+alt+w\"
",
        );
        let kept = load_settings(&paths, &clock).unwrap().value;
        assert_eq!(kept.panic_hotkey.to_string(), "ctrl+shift+f9");
        assert_eq!(kept.lock_cursor_hotkey.to_string(), "ctrl+alt+w");
        assert_eq!(kept.send_window_hotkey.to_string(), "ctrl+alt+win+w");

        // A hand-edited pair that cannot work resets only the hotkeys.
        plant(
            &paths.config_toml(),
            b"schema_version = 1
allow_control = false
panic_hotkey = \"ctrl+vk0xa0\"
lock_cursor_hotkey = \"win+f2\"
",
        );
        let reset = load_settings(&paths, &clock).unwrap();
        assert_eq!(reset.quarantined_corrupt, None);
        assert!(!reset.value.allow_control);
        assert_eq!(reset.value.panic_hotkey, Hotkey::DEFAULT_PANIC);
        assert_eq!(reset.value.lock_cursor_hotkey, Hotkey::DEFAULT_LOCK_CURSOR);
    }

    #[test]
    fn corrupt_toml_and_json_are_quarantined_and_defaults_returned() {
        let dir = TestDir::new("corrupt");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);

        for bad in [
            &b"schema_version = 1\ndevice_name = [unclosed"[..],
            b"\xff\xfe not utf-8",
            b"schema_version = 1\nclose_to_tray = 7\n",
        ] {
            plant(&paths.config_toml(), bad);
            assert_quarantined(
                load_settings(&paths, &clock).unwrap(),
                &paths.config_toml(),
                bad,
            );
        }
        for bad in [
            &b"{\"schema_version\": 1, \"rooms\": [ {"[..],
            b"\xff\xfe",
            b"[]",
            b"{\"schema_version\": 1, \"rooms\": [{\"room_id\": \"zz\"}]}",
            b"{\"rooms\": []}",
        ] {
            plant(&paths.rooms_json(), bad);
            assert_quarantined(
                load_saved_rooms(&paths, &clock).unwrap(),
                &paths.rooms_json(),
                bad,
            );
        }
    }

    #[test]
    fn future_unknown_schema_version_is_quarantined_safely() {
        let dir = TestDir::new("future");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);

        for bad in [
            &b"schema_version = 2\nclose_to_tray = true\n"[..],
            b"schema_version = 99999999999\n",
            b"schema_version = -1\n",
            b"schema_version = \"1\"\n",
        ] {
            plant(&paths.config_toml(), bad);
            assert_quarantined(
                load_settings(&paths, &clock).unwrap(),
                &paths.config_toml(),
                bad,
            );
        }
        for bad in [
            &b"{\"schema_version\": 2, \"rooms\": []}"[..],
            b"{\"schema_version\": 0, \"rooms\": []}",
            b"{\"schema_version\": \"1\", \"rooms\": []}",
        ] {
            plant(&paths.rooms_json(), bad);
            assert_quarantined(
                load_saved_rooms(&paths, &clock).unwrap(),
                &paths.rooms_json(),
                bad,
            );
        }
    }

    #[test]
    fn readonly_or_blocked_directory_returns_typed_io_error() {
        let dir = TestDir::new("blocked");
        let clock = FakeClock::new(NOW);

        // The config "directory" is a regular file.
        let blocked = dir.app_paths();
        fs::write(&blocked.config_dir, b"not a directory").unwrap();
        assert!(matches!(
            save_settings(&blocked, &sample_settings()),
            Err(PersistenceError::Io { .. })
        ));
        assert!(matches!(
            save_saved_rooms(&blocked, &[sample_room(1)]),
            Err(PersistenceError::Io { .. })
        ));
        let loaded = load_settings(&blocked, &clock).unwrap();
        assert_eq!(loaded.value, PersistedSettings::default());
        assert_eq!(loaded.quarantined_corrupt, None);
        assert!(load_saved_rooms(&blocked, &clock).unwrap().value.is_empty());
        assert_eq!(fs::read(&blocked.config_dir).unwrap(), b"not a directory");

        // The files themselves are directories: an error, not "missing"
        // and not "corrupt".
        let paths = AppPaths::with_root(dir.0.join("config2"), dir.0.join("local2"));
        fs::create_dir_all(paths.config_toml()).unwrap();
        fs::create_dir_all(paths.rooms_json()).unwrap();
        assert!(matches!(
            load_settings(&paths, &clock),
            Err(PersistenceError::Io { .. })
        ));
        assert!(matches!(
            load_saved_rooms(&paths, &clock),
            Err(PersistenceError::Io { .. })
        ));
        assert_eq!(entries(&paths.config_dir), ["config.toml", "rooms.json"]);
    }

    #[test]
    fn oversized_or_over_limit_files_are_quarantined() {
        let dir = TestDir::new("limits");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);
        let room = |n| serde_json::to_value(sample_room(n)).unwrap();

        // Over the size limit, even though the content would parse.
        let mut huge = b"schema_version = 1\n".to_vec();
        huge.resize(
            usize::try_from(MAX_PERSISTED_FILE_BYTES).unwrap() + 1,
            b'\n',
        );
        plant(&paths.config_toml(), &huge);
        assert_quarantined(
            load_settings(&paths, &clock).unwrap(),
            &paths.config_toml(),
            &huge,
        );

        let too_many: Vec<_> = (0..=MAX_SAVED_ROOMS).map(|n| room(n as u8)).collect();
        let mut too_many_addrs = room(1);
        too_many_addrs["last_addrs"] = (0..=MAX_SAVED_ADDRS)
            .map(|port| serde_json::json!(format!("10.0.0.1:{}", 1000 + port)))
            .collect();
        let mut long_room_name = room(1);
        long_room_name["room_name"] = "r".repeat(MAX_PERSISTED_NAME_CHARS + 1).into();
        let mut long_host_name = room(1);
        long_host_name["host_name"] = "é".repeat(MAX_PERSISTED_NAME_CHARS + 1).into();
        for rooms in [
            serde_json::Value::Array(too_many),
            serde_json::json!([too_many_addrs]),
            serde_json::json!([long_room_name]),
            serde_json::json!([long_host_name]),
        ] {
            let bad = rooms_json_with(&rooms);
            plant(&paths.rooms_json(), &bad);
            assert_quarantined(
                load_saved_rooms(&paths, &clock).unwrap(),
                &paths.rooms_json(),
                &bad,
            );
        }
        // Exactly at the limits is fine; names count characters, not bytes.
        let mut at_limit = room(1);
        at_limit["host_name"] = "é".repeat(MAX_PERSISTED_NAME_CHARS).into();
        let ok: Vec<_> = (0..MAX_SAVED_ROOMS).map(|_| at_limit.clone()).collect();
        plant(
            &paths.rooms_json(),
            &rooms_json_with(&serde_json::Value::Array(ok)),
        );
        let loaded = load_saved_rooms(&paths, &clock).unwrap();
        assert_eq!(loaded.value.len(), MAX_SAVED_ROOMS);
        assert_eq!(loaded.quarantined_corrupt, None);

        let long_name = format!(
            "schema_version = 1\ndevice_name = \"{}\"\n",
            "n".repeat(MAX_PERSISTED_NAME_CHARS + 1)
        );
        let bad_key = "schema_version = 1\n[per_device.not-a-device-id]\nallow_control = false\n";
        let mut many_devices = String::from("schema_version = 1\n");
        for n in 0..=MAX_PER_DEVICE_ENTRIES {
            many_devices.push_str(&format!("[per_device.{:064x}]\n", n));
        }
        for bad in [long_name, bad_key.to_string(), many_devices] {
            plant(&paths.config_toml(), bad.as_bytes());
            assert_quarantined(
                load_settings(&paths, &clock).unwrap(),
                &paths.config_toml(),
                bad.as_bytes(),
            );
        }
    }

    #[test]
    fn save_rejects_values_over_limits_without_writing() {
        let dir = TestDir::new("save-limits");
        let paths = dir.app_paths();
        let valid_settings = sample_settings();
        let valid_rooms = vec![sample_room(1)];
        save_settings(&paths, &valid_settings).unwrap();
        save_saved_rooms(&paths, &valid_rooms).unwrap();
        let settings_before = fs::read(paths.config_toml()).unwrap();
        let rooms_before = fs::read(paths.rooms_json()).unwrap();

        let long = "x".repeat(MAX_PERSISTED_NAME_CHARS + 1);
        let mut bad_settings = Vec::new();
        bad_settings.push(PersistedSettings {
            device_name: Some(long.clone()),
            ..valid_settings.clone()
        });
        let mut bad_key = valid_settings.clone();
        bad_key
            .per_device
            .insert("not-hex".to_string(), DevicePermissions::default());
        bad_settings.push(bad_key);
        let mut many = valid_settings.clone();
        for n in 0..=MAX_PER_DEVICE_ENTRIES {
            many.per_device
                .insert(format!("{n:064x}"), DevicePermissions::default());
        }
        bad_settings.push(many);
        for bad in &bad_settings {
            assert!(matches!(
                save_settings(&paths, bad),
                Err(PersistenceError::Serialize(_))
            ));
        }

        let too_many: Vec<_> = (0..=MAX_SAVED_ROOMS)
            .map(|n| sample_room(n as u8))
            .collect();
        let mut many_addrs = sample_room(1);
        many_addrs.last_addrs = (0..=MAX_SAVED_ADDRS)
            .map(|port| format!("10.0.0.1:{}", 1000 + port).parse().unwrap())
            .collect();
        let mut long_room = sample_room(1);
        long_room.room_name = long.clone();
        let mut long_host = sample_room(1);
        long_host.host_name = long;
        for bad in [too_many, vec![many_addrs], vec![long_room], vec![long_host]] {
            assert!(matches!(
                save_saved_rooms(&paths, &bad),
                Err(PersistenceError::Serialize(_))
            ));
        }

        // Nothing was written or left behind.
        assert_eq!(fs::read(paths.config_toml()).unwrap(), settings_before);
        assert_eq!(fs::read(paths.rooms_json()).unwrap(), rooms_before);
        assert_eq!(entries(&paths.config_dir), ["config.toml", "rooms.json"]);
    }

    /// One valid wire layout between two devices.
    fn sample_layout() -> WireLayout {
        yoink_proto::WireLayout {
            revision: 3,
            links: vec![yoink_proto::WireLink {
                id: 1,
                a: yoink_proto::WireEdgeRef {
                    device: DeviceId([1; 32]),
                    monitor: "\\\\.\\DISPLAY1".to_string(),
                    side: yoink_proto::WireSide::Right,
                    span: yoink_proto::WireSpan {
                        start: 0,
                        end: u16::MAX,
                    },
                },
                b: yoink_proto::WireEdgeRef {
                    device: DeviceId([2; 32]),
                    monitor: "\\\\.\\DISPLAY2".to_string(),
                    side: yoink_proto::WireSide::Left,
                    span: yoink_proto::WireSpan {
                        start: 0,
                        end: u16::MAX,
                    },
                },
                direction: yoink_proto::WireLinkDirection::Both,
            }],
            positions: vec![
                yoink_proto::WirePosition {
                    device: DeviceId([1; 32]),
                    x: 0.0,
                    y: 0.0,
                },
                yoink_proto::WirePosition {
                    device: DeviceId([2; 32]),
                    x: 40.0,
                    y: 0.0,
                },
            ],
        }
    }

    fn layouts_json_with(layout: &serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({ "schema_version": 1, "layout": layout })).unwrap()
    }

    #[test]
    fn layouts_json_roundtrip_quarantine_and_limits() {
        let dir = TestDir::new("layouts");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);
        let layout = sample_layout();

        // A missing file is `None`, no quarantine, nothing created.
        let loaded = load_layout(&paths, &clock).unwrap();
        assert_eq!(loaded.value, None);
        assert_eq!(loaded.quarantined_corrupt, None);
        assert!(!paths.config_dir.exists());

        // Save then load round-trips the wire layout exactly.
        save_layout(&paths, &layout).unwrap();
        assert_eq!(entries(&paths.config_dir), ["layouts.json"]);
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(paths.layouts_json()).unwrap()).unwrap();
        assert_eq!(json["schema_version"], LAYOUTS_SCHEMA_VERSION);
        assert_eq!(json["layout"]["revision"], 3);
        let loaded = load_layout(&paths, &clock).unwrap();
        assert_eq!(loaded.value, Some(layout.clone()));
        assert_eq!(loaded.quarantined_corrupt, None);

        // Corrupt files quarantine to `None`.
        for bad in [
            &b"{\"schema_version\": 1, \"layout\": {"[..],
            b"\xff\xfe",
            b"[]",
            b"{\"layout\": {}}",
            b"{\"schema_version\": 2, \"layout\": {}}",
            b"{\"schema_version\": \"1\", \"layout\": {}}",
            b"{\"schema_version\": 1, \"layout\": \"zz\"}",
        ] {
            plant(&paths.layouts_json(), bad);
            let outcome = load_layout(&paths, &clock).unwrap();
            assert_quarantined(outcome, &paths.layouts_json(), bad);
        }

        // Wire bounds are re-checked on load: over-limit content is
        // corrupt even though the JSON parses.
        let value = serde_json::to_value(&layout).unwrap();
        let mut too_many_links = value.clone();
        too_many_links["links"] = (0..=yoink_proto::MAX_LINKS)
            .map(|i| {
                let mut link = value["links"][0].clone();
                link["id"] = (i as u64).into();
                link
            })
            .collect();
        let mut bad_span = value.clone();
        bad_span["links"][0]["a"]["span"] = serde_json::json!({ "start": 9, "end": 9 });
        let mut bad_monitor_id = value.clone();
        bad_monitor_id["links"][0]["a"]["monitor"] = "".into();
        let mut nan_position = value.clone();
        nan_position["positions"][0]["x"] = f64::NAN.into();
        for layout_json in [too_many_links, bad_span, bad_monitor_id, nan_position] {
            let bad = layouts_json_with(&layout_json);
            plant(&paths.layouts_json(), &bad);
            assert_quarantined(
                load_layout(&paths, &clock).unwrap(),
                &paths.layouts_json(),
                &bad,
            );
        }

        // Saving an over-limit layout is refused without writing.
        save_layout(&paths, &layout).unwrap();
        let before = fs::read(paths.layouts_json()).unwrap();
        let mut over = layout.clone();
        over.links = (0..=yoink_proto::MAX_LINKS)
            .map(|i| yoink_proto::WireLink {
                id: i as u64,
                ..layout.links[0].clone()
            })
            .collect();
        assert!(matches!(
            save_layout(&paths, &over),
            Err(PersistenceError::Serialize(_))
        ));
        assert_eq!(fs::read(paths.layouts_json()).unwrap(), before);
        assert_eq!(entries(&paths.config_dir), ["layouts.json"]);
    }
}
