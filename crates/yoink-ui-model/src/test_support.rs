//! Hand-built snapshots for view-model tests.

use std::collections::BTreeMap;

use yoink_core::{
    ControlState, DeviceInfo, Hotkey, MapPlacement, MemberInfo, RoomState, Settings, Snapshot,
    StartState,
};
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
            address: None,
        },
        identity_corrupted: false,
        room: RoomState::Idle,
        can_arrange: false,
        active_room_name: None,
        looking_for: None,
        host_pairing_code: None,
        host_address: None,
        listen_port: Some(yoink_core::DEFAULT_PORT),
        discovered: Vec::new(),
        saved_rooms: Vec::new(),
        trusted_peers: Vec::new(),
        roster: Vec::new(),
        round_trips: BTreeMap::new(),
        original_host: None,
        next_host: None,
        pending_joins: Vec::new(),
        notices: Vec::new(),
        layout: yoink_layout::Layout::default(),
        broken_links: Vec::new(),
        control: ControlState::Local,
        floor: yoink_core::FloorState::Holder,
        cursor_locked: false,
        visitor_has_mouse: false,
        remote_session: false,
        activity: Vec::new(),
        transfers: Vec::new(),
        windows: Vec::new(),
        update: yoink_core::UpdateState::Unknown,
        settings: Settings {
            device_name: "Desk PC".to_owned(),
            sharing_paused: false,
            close_to_tray: true,
            allow_control: true,
            start_with_windows: StartState::Off,
            open_after_start: false,
            panic_hotkey: Hotkey::DEFAULT_PANIC,
            lock_cursor_hotkey: Hotkey::DEFAULT_LOCK_CURSOR,
            send_window_hotkey: Hotkey::DEFAULT_SEND_WINDOW,
            windows_leave: true,
            minimap_placement: MapPlacement::TopCentre,
            per_device: BTreeMap::new(),
            clipboard_sharing: true,
        },
    }
}

/// Someone in the room, without monitors.
pub(crate) fn member(id: u8, name: &str, is_host: bool, online: bool) -> MemberInfo {
    MemberInfo {
        device_id: device(id),
        cert_fp: cert(id),
        name: name.to_owned(),
        display_disambiguator: None,
        is_host,
        online,
        addrs: Vec::new(),
        monitors: Vec::new(),
        sharing_paused: false,
    }
}
