//! The core/UI contract (spec 3.3). The UI renders a [`Snapshot`] and
//! sends [`Command`]s; it holds no business logic. The engine runs on its
//! own thread and communicates only by messages, which keeps it testable
//! without a UI and makes the later service/UI split cheap.
//!
//! Phase 0 ships the minimal contract the application shell needs:
//! one command, one event, and a snapshot covering device identity,
//! room state and settings. The remaining commands (rooms, pairing,
//! layout, transfers, streams) arrive in phase 1 (P1-T7).

use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread;
use std::time::Duration;

use yoink_proto::WireErrorCode;

/// Commands the UI sends into the engine (spec 3.3).
#[derive(Debug, Clone)]
pub enum Command {
    /// Pause or resume all outbound sharing (input routing, clipboard,
    /// streams). While paused, nothing leaves this device.
    SetSharingPaused(bool),
}

/// Events the engine raises for the UI (spec 3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The snapshot changed; re-read it with [`CoreHandle::snapshot`].
    SnapshotChanged,
}

/// Identity of the device this process runs on (phase-0 fields).
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    /// Display name reported to other devices in a room.
    pub name: String,
}

/// Where this device is in the room lifecycle (spec 3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomState {
    /// Not in a room.
    Idle,
    /// This device created a room and is accepting members.
    Hosting,
    /// A join request is in flight.
    Joining,
    /// This device is an active member of a room.
    Joined,
    /// The room connection dropped and the engine is re-establishing it.
    Reconnecting,
}

/// Something the user should be told about, in plain words (spec 3.3).
/// Carries no secrets: never a key, code or file content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// This device's identity file was damaged and a new identity was made;
    /// other devices must pair with it again.
    IdentityCorrupted,
    /// The settings file was damaged; defaults are in use and the old file
    /// was set aside.
    SettingsRecoveredFromCorruption,
    /// This device is already in a room; leave it first.
    AlreadyInRoom,
    /// Another session for the same device is already connected.
    DuplicateDeviceSession,
    /// The other device does not trust this one; pair first.
    AuthenticationRequired,
    /// The other device sent something unexpected and the connection was
    /// closed.
    ProtocolError,
    /// The address typed in is not a valid address.
    InvalidAddress(String),
    /// The other device runs a Yoink version this one cannot talk to.
    IncompatibleVersion {
        /// The major protocol version the other device speaks.
        peer_major: u16,
        /// The major protocol version this device speaks.
        local_major: u16,
    },
    /// Pairing failed: the code was wrong or had expired.
    PairingFailed,
    /// Too many wrong pairing codes; pairing is blocked for a while.
    PairingLockedOut {
        /// Seconds until pairing may be tried again.
        seconds: u32,
    },
    /// The host said no to the join request.
    JoinDenied,
    /// The host did not answer the join request in time.
    JoinTimedOut,
    /// The room already has the most devices it can hold.
    RoomFull,
    /// The host removed this device from the room.
    RemovedByHost,
    /// The host closed the room.
    RoomClosedByHost,
    /// The connection to the room dropped; trying to get it back.
    ConnectionLostReconnecting,
    /// The connection could not be restored in time; this device has left
    /// the room.
    DisconnectedTimeout,
    /// A firewall seems to block the connection to another device.
    FirewallBlocked {
        /// The other device's display name.
        peer_name: String,
    },
}

impl Notice {
    /// The notice to show for a reason code received from a peer.
    pub fn from_wire_error(code: WireErrorCode) -> Self {
        match code {
            WireErrorCode::IncompatibleVersion {
                peer_major,
                supported_major,
            } => Self::IncompatibleVersion {
                peer_major,
                local_major: supported_major,
            },
            WireErrorCode::RoomFull => Self::RoomFull,
            WireErrorCode::JoinDenied => Self::JoinDenied,
            WireErrorCode::JoinTimedOut => Self::JoinTimedOut,
            WireErrorCode::AlreadyInRoom => Self::AlreadyInRoom,
            WireErrorCode::DuplicateDevice => Self::DuplicateDeviceSession,
            WireErrorCode::RemovedByHost => Self::RemovedByHost,
            WireErrorCode::RoomClosedByHost => Self::RoomClosedByHost,
            WireErrorCode::Unauthenticated => Self::AuthenticationRequired,
            WireErrorCode::PairingFailed | WireErrorCode::PairingExpired => Self::PairingFailed,
            WireErrorCode::PairingLockedOut { retry_after_secs } => Self::PairingLockedOut {
                seconds: retry_after_secs,
            },
            WireErrorCode::ProtocolViolation => Self::ProtocolError,
        }
    }
}

/// Tunable device settings visible in the snapshot.
#[derive(Debug, Clone)]
pub struct Settings {
    /// When `true`, no input, clipboard or stream data leaves this device.
    pub sharing_paused: bool,
}

/// The read model the UI renders (spec 3.3). The engine replaces the whole
/// snapshot atomically on every state change, so readers never observe a
/// torn state.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// This device's identity.
    pub this_device: DeviceInfo,
    /// Current room lifecycle state.
    pub room: RoomState,
    /// Current settings.
    pub settings: Settings,
}

/// Receives [`Event`]s raised by the engine (spec 3.3). Cloning shares one
/// queue, so events are split between clones rather than broadcast; phase
/// 0 has a single consumer.
#[derive(Clone)]
pub struct EventReceiver {
    /// `mpsc::Receiver` is not `Sync`; the mutex serializes receivers.
    inner: Arc<Mutex<mpsc::Receiver<Event>>>,
}

impl EventReceiver {
    /// Blocks until an event arrives or the engine is gone.
    pub fn recv(&self) -> Result<Event, mpsc::RecvError> {
        lock(&self.inner).recv()
    }

    /// Blocks up to `timeout` for an event.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Event, mpsc::RecvTimeoutError> {
        lock(&self.inner).recv_timeout(timeout)
    }

    /// Returns an event if one is already queued.
    pub fn try_recv(&self) -> Result<Event, mpsc::TryRecvError> {
        lock(&self.inner).try_recv()
    }
}

/// Locks the receiver, recovering from a poisoned lock.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The UI-facing handle into the engine (spec 3.3). Cheap to clone; the
/// engine thread exits when every clone is dropped.
#[derive(Clone)]
pub struct CoreHandle {
    /// Command channel into the engine thread.
    commands: mpsc::Sender<Command>,
    /// The latest published snapshot, swapped atomically per change.
    snapshot: Arc<RwLock<Arc<Snapshot>>>,
    /// The shared event queue.
    events: EventReceiver,
}

impl CoreHandle {
    /// Starts the engine on a dedicated thread and returns its handle.
    /// If the OS refuses the thread the handle still works, but commands
    /// go nowhere and [`CoreHandle::events`] reports a closed channel.
    pub fn spawn() -> Self {
        let (commands_tx, commands_rx) = mpsc::channel();
        let (events_tx, events_rx) = mpsc::channel();
        let snapshot = Arc::new(RwLock::new(Arc::new(Snapshot::initial())));
        let engine_snapshot = Arc::clone(&snapshot);
        // Dropping the JoinHandle detaches the engine thread; a failed
        // spawn leaves a dead engine, which `send`/`events` handle.
        let _ = thread::Builder::new()
            .name("yoink-core".into())
            .spawn(move || engine_loop(commands_rx, events_tx, engine_snapshot));
        Self {
            commands: commands_tx,
            snapshot,
            events: EventReceiver {
                inner: Arc::new(Mutex::new(events_rx)),
            },
        }
    }

    /// Sends a command to the engine. A dead engine silently drops it.
    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// The current snapshot; replaced atomically on every state change.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        match self.snapshot.read() {
            Ok(guard) => Arc::clone(&guard),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    /// A receiver for engine events (see [`EventReceiver`]).
    pub fn events(&self) -> EventReceiver {
        self.events.clone()
    }
}

/// The engine's phase-0 loop: apply each command, publish the new
/// snapshot, raise `SnapshotChanged`. Exits when every [`CoreHandle`] is
/// dropped and the command channel closes.
fn engine_loop(
    commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    snapshot: Arc<RwLock<Arc<Snapshot>>>,
) {
    while let Ok(command) = commands.recv() {
        let mut next = current(&snapshot);
        apply(&mut next, command);
        match snapshot.write() {
            Ok(mut guard) => *guard = Arc::new(next),
            Err(mut poisoned) => **poisoned.get_mut() = Arc::new(next),
        }
        // The snapshot is already published before the event fires, so a
        // UI that reacts to `SnapshotChanged` always sees the new state.
        let _ = events.send(Event::SnapshotChanged);
    }
}

/// Clones the latest snapshot out of the lock for modification.
fn current(snapshot: &Arc<RwLock<Arc<Snapshot>>>) -> Snapshot {
    match snapshot.read() {
        Ok(guard) => (**guard).clone(),
        Err(poisoned) => (***poisoned.get_ref()).clone(),
    }
}

/// The phase-0 state transition table.
fn apply(snapshot: &mut Snapshot, command: Command) {
    match command {
        Command::SetSharingPaused(paused) => snapshot.settings.sharing_paused = paused,
    }
}

impl Snapshot {
    /// The snapshot a fresh engine starts with.
    fn initial() -> Self {
        Self {
            this_device: DeviceInfo {
                name: device_name(),
            },
            room: RoomState::Idle,
            settings: Settings {
                sharing_paused: false,
            },
        }
    }
}

/// The OS-reported machine name, falling back to a generic label.
fn device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Yoink device".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn core_handle_command_updates_snapshot_and_emits_event() {
        let core = CoreHandle::spawn();
        assert!(!core.snapshot().settings.sharing_paused);
        core.send(Command::SetSharingPaused(true));
        // Bounded wait: a live engine answers well inside two seconds.
        assert!(matches!(
            core.events().recv_timeout(Duration::from_secs(2)),
            Ok(Event::SnapshotChanged)
        ));
        // The event is raised only after the snapshot is published.
        assert!(core.snapshot().settings.sharing_paused);
    }

    #[test]
    fn initial_snapshot_is_idle_with_a_device_name() {
        let core = CoreHandle::spawn();
        let snapshot = core.snapshot();
        assert_eq!(snapshot.room, RoomState::Idle);
        assert!(!snapshot.this_device.name.is_empty());
    }

    #[test]
    fn notice_from_wire_error_matches_table() {
        use yoink_proto::WireErrorCode as W;
        let table = [
            (
                W::IncompatibleVersion {
                    peer_major: 2,
                    supported_major: 1,
                },
                Notice::IncompatibleVersion {
                    peer_major: 2,
                    local_major: 1,
                },
            ),
            (W::RoomFull, Notice::RoomFull),
            (W::JoinDenied, Notice::JoinDenied),
            (W::JoinTimedOut, Notice::JoinTimedOut),
            (W::AlreadyInRoom, Notice::AlreadyInRoom),
            (W::DuplicateDevice, Notice::DuplicateDeviceSession),
            (W::RemovedByHost, Notice::RemovedByHost),
            (W::RoomClosedByHost, Notice::RoomClosedByHost),
            (W::Unauthenticated, Notice::AuthenticationRequired),
            (W::PairingFailed, Notice::PairingFailed),
            (W::PairingExpired, Notice::PairingFailed),
            (
                W::PairingLockedOut {
                    retry_after_secs: 90,
                },
                Notice::PairingLockedOut { seconds: 90 },
            ),
            (W::ProtocolViolation, Notice::ProtocolError),
        ];
        assert_eq!(table.len(), 13);
        for (code, notice) in table {
            assert_eq!(Notice::from_wire_error(code), notice, "{code:?}");
        }
    }
}
