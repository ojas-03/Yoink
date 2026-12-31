//! The Yoink engine: room state, control sessions, clipboard policy,
//! file transfers and stream management. Runs on Tokio and talks to the
//! UI only through the `CoreHandle` contract (spec 3.3). Depends on the
//! `yoink-platform` traits, never on `yoink-platform-windows`; the binary
//! wires the real implementations in.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod contract;
pub mod control;
pub mod edge;
mod engine;
pub mod files;
pub mod layout;
pub mod layout_wire;
pub mod minimap;
pub mod persistence;
pub mod room;
pub mod succession;
pub mod update;
mod windows;

pub use contract::{
    Command, ControlState, CoreHandle, DEFAULT_PORT, DeviceInfo, EngineConfig, Event,
    EventReceiver, FloorState, MAX_ACTIVITY, MAX_NOTICES, Notice, RecvEventError, RoomState,
    RoomTarget, SendTrouble, Settings, ShareDirection, ShareKind, ShareRecord, SharedWindow,
    SharedWindowState, Snapshot, TransferInfo, TransferState, TryRecvEventError, WindowTrouble,
};

pub use files::TransferEnd;

/// The platform types needed to start the engine, re-exported so the
/// binary needs no direct `yoink-platform` dependency.
pub use yoink_platform::{
    AppPaths, Autostart, Displays, Hotkey, InputDevices, MapPlacement, SecretStore, StartState,
    WindowCatalog, WindowId, WindowInfo, format_size,
};

pub use control::{
    ControlAction, ControlInputs, ControlMachine, ControlPhase, ENTER_DEADLINE_MS, PROBE_SAMPLES,
    PendingEnter, ProbeSummary, SESSION_LEASE_MS, SESSION_PING_MS,
};
pub use edge::{CORNER_DEAD_PX, DRAG_PUSH_MS, DRAG_PUSH_PX, EdgeInputs, EdgeTrigger};
pub use layout::{LayoutAction, LayoutMachine, LayoutReject};
pub use layout_wire::{
    LayoutWireError, layout_device, layout_from_wire, layout_to_wire, monitor_from_wire,
    monitor_to_wire, proto_device,
};

pub use persistence::{
    DevicePermissions, LAYOUTS_SCHEMA_VERSION, LoadOutcome, MAX_PER_DEVICE_ENTRIES,
    MAX_PERSISTED_FILE_BYTES, MAX_PERSISTED_NAME_CHARS, MAX_SAVED_ADDRS, MAX_SAVED_ROOMS,
    PersistedLayout, PersistedSettings, ROOMS_SCHEMA_VERSION, SETTINGS_SCHEMA_VERSION, SavedHost,
    SavedRoom, load_layout, load_saved_rooms, load_settings, save_layout, save_saved_rooms,
    save_settings,
};

pub use yoink_net::discovery::DiscoveredRoom;
pub use yoink_net::pairing::PairingCode;
pub use yoink_net::trust::TrustedPeer;

pub use room::{
    ANY_ROOM, JOIN_APPROVAL_TIMEOUT_MS, MEMBER_UNREACHABLE_EVICT_MS, MemberInfo, PendingJoin,
    RECONNECT_GIVE_UP_MS, RoomAction, RoomAdvert, RoomMachine,
};
pub use succession::{Succession, next_host, rank_order};
pub use update::{UPDATE_KEY, UpdateError, UpdateState, Updates, Version};

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-core";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
