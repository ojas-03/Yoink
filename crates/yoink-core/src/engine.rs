//! The engine thread (spec 3.3). [`Engine`] owns every piece of state,
//! applies [`Command`]s one at a time and publishes a fresh [`Snapshot`]
//! after each change, followed by [`Event::SnapshotChanged`] and any
//! [`Event::Notice`]s the change raised.
//!
//! The thread runs a multi-thread Tokio runtime but drives the engine
//! itself with `block_on`, so engine state never leaves the `yoink-core`
//! thread and needs no locks. The worker threads are for tasks the engine
//! spawns (the QUIC endpoint and connections from P1-T7b), so the engine's
//! synchronous file writes never stall network I/O.
//!
//! Room commands are answered with [`Notice::NotYetAvailable`] until
//! networking lands (P1-T7b).

use std::collections::BTreeMap;
use std::sync::{Arc, mpsc};
use std::thread;

use yoink_net::identity::{DeviceIdentity, IdentityError, IdentityStore, default_device_name};
use yoink_net::trust::TrustStore;
use yoink_platform::AppPaths;
use yoink_proto::{DeviceId, MAX_NAME_CHARS, sanitize_name};

use crate::contract::{
    Command, DeviceInfo, EngineConfig, Event, MAX_NOTICES, Notice, Settings, SharedSnapshot,
    Snapshot,
};
use crate::persistence::{
    MAX_PER_DEVICE_ENTRIES, PersistedSettings, load_saved_rooms, load_settings, save_settings,
};

/// Tokio worker threads beside the engine thread. The engine loop itself
/// runs on the `yoink-core` thread; two workers carry the network tasks
/// of a five-device room with room to spare, and stay idle until then.
const ENGINE_WORKER_THREADS: usize = 2;

/// The device id shown while this device has no usable identity.
const NO_DEVICE_ID: DeviceId = DeviceId([0; 32]);

/// Starts the engine thread and returns once it has published its first
/// snapshot, or once it has failed to start. A failed start drops
/// `commands` and `events`, so the handle sees a stopped engine.
pub(crate) fn start(
    config: EngineConfig,
    commands: async_channel::Receiver<Command>,
    events: async_channel::Sender<Event>,
    snapshot: SharedSnapshot,
) {
    let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
    let spawned = thread::Builder::new()
        .name("yoink-core".into())
        .spawn(move || run_thread(config, commands, events, snapshot, ready_tx));
    match spawned {
        // An error means the thread ended without signalling: it already
        // logged why, and the handle shows a stopped engine.
        Ok(_detached) => {
            let _ = ready_rx.recv();
        }
        Err(e) => tracing::error!(error = %e, "could not start the engine thread"),
    }
}

/// The body of the `yoink-core` thread.
fn run_thread(
    config: EngineConfig,
    commands: async_channel::Receiver<Command>,
    events: async_channel::Sender<Event>,
    snapshot: SharedSnapshot,
    ready: mpsc::SyncSender<()>,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(ENGINE_WORKER_THREADS)
        .thread_name("yoink-core-worker")
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            tracing::error!(error = %e, "could not start the engine runtime");
            return;
        }
    };
    let mut engine = Engine::load(config, events, snapshot);
    engine.publish();
    let _ = ready.send(());
    runtime.block_on(engine.run(commands));
    tracing::info!("engine stopped: every handle was dropped");
}

/// All engine state. Lives on the `yoink-core` thread only.
struct Engine {
    /// Where the engine's files live.
    paths: AppPaths,
    /// Loads and resets this device's identity.
    identity_store: IdentityStore,
    /// This device's identity; `None` while corrupted or unavailable.
    identity: Option<DeviceIdentity>,
    /// The identity file is damaged and the user has not confirmed a reset.
    identity_corrupted: bool,
    /// Paired devices; `None` if `trust.json` could not be read.
    trust: Option<TrustStore>,
    /// Settings as stored in `config.toml`.
    settings: PersistedSettings,
    /// The computer name, used when the user has not chosen a name.
    computer_name: String,
    /// The working copy of the snapshot. Fields derived from the state
    /// above are refreshed by [`Engine::publish`].
    view: Snapshot,
    /// Where snapshots are published for the handles.
    published: SharedSnapshot,
    /// The UI's event queue.
    events: async_channel::Sender<Event>,
    /// Events raised by the current command, sent after the next publish
    /// so the UI always finds them reflected in the snapshot.
    outbox: Vec<Event>,
    /// The state changed since the last publish.
    dirty: bool,
}

impl Engine {
    /// Loads settings, identity, trust store and saved rooms. Never fails:
    /// each problem becomes a notice and the engine runs with defaults.
    fn load(
        config: EngineConfig,
        events: async_channel::Sender<Event>,
        published: SharedSnapshot,
    ) -> Self {
        // `bind_addr` and `enable_mdns` are used from P1-T7b.
        let EngineConfig {
            paths,
            secrets,
            clock,
            bind_addr: _,
            enable_mdns: _,
        } = config;
        let mut notices = Vec::new();

        let settings = match load_settings(&paths, clock.as_ref()) {
            Ok(outcome) => {
                if outcome.quarantined_corrupt.is_some() {
                    notices.push(Notice::SettingsRecoveredFromCorruption);
                }
                outcome.value
            }
            Err(e) => {
                tracing::warn!(error = %e, "settings could not be read; using defaults");
                notices.push(Notice::StorageUnavailable);
                PersistedSettings::default()
            }
        };

        let identity_store = IdentityStore::new(paths.clone(), secrets, Arc::clone(&clock));
        let (identity, identity_corrupted) = match identity_store.load_or_create() {
            Ok(identity) => (Some(identity), false),
            Err(IdentityError::Corrupted { .. }) => {
                notices.push(Notice::IdentityCorrupted);
                (None, true)
            }
            Err(e) => {
                tracing::warn!(error = %e, "identity could not be loaded or created");
                notices.push(Notice::StorageUnavailable);
                (None, false)
            }
        };

        let trust = match TrustStore::load(&paths, clock.as_ref()) {
            Ok((store, moved)) => {
                if moved.is_some() {
                    notices.push(Notice::SettingsRecoveredFromCorruption);
                }
                Some(store)
            }
            Err(e) => {
                tracing::warn!(error = %e, "paired devices could not be read");
                notices.push(Notice::StorageUnavailable);
                None
            }
        };

        let mut view = Snapshot::placeholder();
        match load_saved_rooms(&paths, clock.as_ref()) {
            Ok(outcome) => {
                if outcome.quarantined_corrupt.is_some() {
                    notices.push(Notice::SettingsRecoveredFromCorruption);
                }
                view.saved_rooms = outcome.value;
            }
            Err(e) => {
                tracing::warn!(error = %e, "saved rooms could not be read");
                notices.push(Notice::StorageUnavailable);
            }
        }

        let mut engine = Self {
            paths,
            identity_store,
            identity,
            identity_corrupted,
            trust,
            settings,
            computer_name: default_device_name(),
            view,
            published,
            events,
            outbox: Vec::new(),
            dirty: true,
        };
        // One notice per kind of startup problem is enough.
        for notice in notices {
            if !engine.view.notices.contains(&notice) {
                engine.raise(notice);
            }
        }
        engine
    }

    /// The command loop. Ends when every handle is dropped.
    ///
    /// P1-T7b turns this into a `tokio::select!` over `commands` and the
    /// network event sources, each arm calling a handler and then
    /// [`Engine::publish_if_dirty`].
    async fn run(mut self, commands: async_channel::Receiver<Command>) {
        while let Ok(command) = commands.recv().await {
            self.handle(command);
            self.publish_if_dirty();
        }
    }

    /// Applies one command to the state. Never blocks on the network.
    fn handle(&mut self, command: Command) {
        tracing::debug!(command = command_kind(&command), "command received");
        match command {
            Command::CreateRoom { .. }
            | Command::JoinRoom { .. }
            | Command::AnswerJoinRequest { .. }
            | Command::LeaveRoom
            | Command::RemoveMember { .. } => self.refuse_room_command(),
            Command::DismissNotice { index } => {
                if index < self.view.notices.len() {
                    self.view.notices.remove(index);
                    self.dirty = true;
                }
            }
            Command::UpdateDeviceName { name } => {
                let clean = sanitize_name(&name, MAX_NAME_CHARS);
                // Nothing left means "use the computer name".
                let chosen = (!clean.is_empty()).then_some(clean);
                self.update_settings(|s| s.device_name = chosen);
            }
            Command::UpdateDevicePermissions { device, perms } => {
                let key = device.to_hex();
                if !self.settings.per_device.contains_key(&key)
                    && self.settings.per_device.len() >= MAX_PER_DEVICE_ENTRIES
                {
                    tracing::warn!("per-device permissions are full; change refused");
                    self.raise(Notice::StorageUnavailable);
                    return;
                }
                self.update_settings(|s| {
                    s.per_device.insert(key, perms);
                });
            }
            Command::RemoveTrustedDevice { device } => self.remove_trusted_device(&device),
            Command::SetCloseToTray(on) => self.update_settings(|s| s.close_to_tray = on),
            Command::SetSharingPaused(paused) => {
                self.update_settings(|s| s.sharing_paused = paused);
            }
            Command::ConfirmResetIdentity => self.reset_identity(),
        }
    }

    /// Answers a room command until networking lands (P1-T7b).
    fn refuse_room_command(&mut self) {
        let notice = if self.identity_corrupted {
            Notice::IdentityCorrupted
        } else if self.identity.is_none() {
            // The identity could not be created (storage problem).
            Notice::StorageUnavailable
        } else {
            Notice::NotYetAvailable
        };
        self.raise(notice);
    }

    /// Applies `change` to the settings and saves them if anything
    /// changed. A failed save keeps the new values in memory and raises
    /// [`Notice::StorageUnavailable`].
    fn update_settings(&mut self, change: impl FnOnce(&mut PersistedSettings)) {
        let mut next = self.settings.clone();
        change(&mut next);
        if next == self.settings {
            return;
        }
        self.settings = next;
        self.dirty = true;
        if let Err(e) = save_settings(&self.paths, &self.settings) {
            tracing::warn!(error = %e, "settings could not be saved; keeping them in memory");
            self.raise(Notice::StorageUnavailable);
        }
    }

    /// Forgets a paired device and its permissions.
    fn remove_trusted_device(&mut self, device: &DeviceId) {
        let removed = self.trust.as_mut().map(|trust| trust.remove(device));
        match removed {
            Some(Ok(true)) => self.dirty = true,
            Some(Ok(false)) | None => {}
            Some(Err(e)) => {
                // `TrustStore::remove` changes nothing when the write
                // fails, so the device stays listed as paired.
                tracing::warn!(error = %e, "paired device could not be removed");
                self.raise(Notice::StorageUnavailable);
            }
        }
        let key = device.to_hex();
        self.update_settings(|s| {
            s.per_device.remove(&key);
        });
    }

    /// Replaces a corrupted identity after the user agreed.
    fn reset_identity(&mut self) {
        if !self.identity_corrupted {
            return;
        }
        match self.identity_store.confirm_reset_corrupted() {
            Ok((identity, _moved)) => {
                self.identity = Some(identity);
                self.identity_corrupted = false;
                self.dirty = true;
            }
            Err(e) => {
                tracing::warn!(error = %e, "identity could not be reset");
                self.raise(Notice::StorageUnavailable);
            }
        }
    }

    /// Adds a notice (dropping the oldest past [`MAX_NOTICES`]) and queues
    /// it as an event.
    fn raise(&mut self, notice: Notice) {
        tracing::info!(notice = notice_kind(&notice), "notice raised");
        let notices = &mut self.view.notices;
        if notices.len() >= MAX_NOTICES {
            let excess = notices.len() + 1 - MAX_NOTICES;
            notices.drain(..excess);
        }
        notices.push(notice.clone());
        self.outbox.push(Event::Notice(notice));
        self.dirty = true;
    }

    /// Publishes if the state changed since the last publish.
    fn publish_if_dirty(&mut self) {
        if self.dirty {
            self.publish();
        }
    }

    /// Refreshes the derived snapshot fields, swaps the published snapshot
    /// and then sends `SnapshotChanged` and the queued events, so a UI
    /// reacting to an event always reads the new state.
    fn publish(&mut self) {
        self.refresh_view();
        let next = Arc::new(self.view.clone());
        match self.published.write() {
            Ok(mut guard) => *guard = next,
            Err(mut poisoned) => **poisoned.get_mut() = next,
        }
        self.dirty = false;
        let outbox = std::mem::take(&mut self.outbox);
        for event in std::iter::once(Event::SnapshotChanged).chain(outbox) {
            if let Err(async_channel::TrySendError::Full(_)) = self.events.try_send(event) {
                // The snapshot holds everything the event said.
                tracing::debug!("event queue full; event dropped");
            }
        }
    }

    /// Recomputes the snapshot fields that mirror engine state.
    fn refresh_view(&mut self) {
        let name = self
            .settings
            .device_name
            .as_deref()
            .map(|n| sanitize_name(n, MAX_NAME_CHARS))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| self.computer_name.clone());
        self.view.this_device = match &self.identity {
            Some(identity) => DeviceInfo {
                id: identity.device_id(),
                fp_prefix: identity.cert_fingerprint().prefix_hex(),
                name: name.clone(),
            },
            None => DeviceInfo {
                id: NO_DEVICE_ID,
                fp_prefix: String::new(),
                name: name.clone(),
            },
        };
        self.view.identity_corrupted = self.identity_corrupted;
        self.view.trusted_peers = self
            .trust
            .as_ref()
            .map(TrustStore::list)
            .unwrap_or_default();
        // Keys were checked on load and are written only from `DeviceId`s.
        let per_device: BTreeMap<_, _> = self
            .settings
            .per_device
            .iter()
            .filter_map(|(key, perms)| DeviceId::from_hex(key).map(|id| (id, perms.clone())))
            .collect();
        self.view.settings = Settings {
            device_name: name,
            sharing_paused: self.settings.sharing_paused,
            close_to_tray: self.settings.close_to_tray,
            per_device,
        };
    }
}

/// The command's name for logs; never its payload (I6).
fn command_kind(command: &Command) -> &'static str {
    match command {
        Command::CreateRoom { .. } => "CreateRoom",
        Command::JoinRoom { .. } => "JoinRoom",
        Command::AnswerJoinRequest { .. } => "AnswerJoinRequest",
        Command::LeaveRoom => "LeaveRoom",
        Command::RemoveMember { .. } => "RemoveMember",
        Command::DismissNotice { .. } => "DismissNotice",
        Command::UpdateDeviceName { .. } => "UpdateDeviceName",
        Command::UpdateDevicePermissions { .. } => "UpdateDevicePermissions",
        Command::RemoveTrustedDevice { .. } => "RemoveTrustedDevice",
        Command::SetCloseToTray(_) => "SetCloseToTray",
        Command::SetSharingPaused(_) => "SetSharingPaused",
        Command::ConfirmResetIdentity => "ConfirmResetIdentity",
    }
}

/// The notice's name for logs; never its payload (I6).
fn notice_kind(notice: &Notice) -> &'static str {
    match notice {
        Notice::IdentityCorrupted => "IdentityCorrupted",
        Notice::SettingsRecoveredFromCorruption => "SettingsRecoveredFromCorruption",
        Notice::StorageUnavailable => "StorageUnavailable",
        Notice::NotYetAvailable => "NotYetAvailable",
        Notice::AlreadyInRoom => "AlreadyInRoom",
        Notice::DuplicateDeviceSession => "DuplicateDeviceSession",
        Notice::AuthenticationRequired => "AuthenticationRequired",
        Notice::ProtocolError => "ProtocolError",
        Notice::InvalidAddress(_) => "InvalidAddress",
        Notice::IncompatibleVersion { .. } => "IncompatibleVersion",
        Notice::PairingFailed => "PairingFailed",
        Notice::PairingLockedOut { .. } => "PairingLockedOut",
        Notice::JoinDenied => "JoinDenied",
        Notice::JoinTimedOut => "JoinTimedOut",
        Notice::RoomFull => "RoomFull",
        Notice::RemovedByHost => "RemovedByHost",
        Notice::RoomClosedByHost => "RoomClosedByHost",
        Notice::ConnectionLostReconnecting => "ConnectionLostReconnecting",
        Notice::DisconnectedTimeout => "DisconnectedTimeout",
        Notice::FirewallBlocked { .. } => "FirewallBlocked",
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use yoink_net::identity::{IdentityStore, default_device_name};
    use yoink_net::pairing::PairingCode;
    use yoink_net::trust::{TrustStore, TrustedPeer};
    use yoink_platform::AppPaths;
    use yoink_proto::{CertFingerprint, DeviceId};
    use yoink_testkit::{FakeClock, MemSecretStore};

    use crate::contract::{
        Command, CoreHandle, EngineConfig, Event, EventReceiver, MAX_NOTICES, Notice, RoomState,
        RoomTarget, Snapshot, TryRecvEventError,
    };
    use crate::persistence::{DevicePermissions, PersistedSettings, load_settings, save_settings};

    /// The wall-clock time every test clock starts at.
    const NOW: u64 = 1_700_000_000;

    /// Upper bound for anything a live engine must do; a hang guard only,
    /// never a sleep.
    const HANG_GUARD: Duration = Duration::from_secs(10);

    /// Distinguishes test directories created by one test process.
    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A fresh directory under the system temp dir, removed on drop.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "yoink-engine-test-{}-{n}-{label}",
                std::process::id()
            ));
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

    /// A headless engine config: fake clock and secret store, no mDNS.
    fn config(paths: &AppPaths) -> EngineConfig {
        EngineConfig {
            paths: paths.clone(),
            secrets: Arc::new(MemSecretStore),
            clock: Arc::new(FakeClock::new(NOW)),
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            enable_mdns: false,
        }
    }

    /// Runs `future` to completion under the hang guard.
    fn block_on<T>(future: impl Future<Output = T>) -> T {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::time::timeout(HANG_GUARD, future)
                .await
                .expect("the engine did not answer in time")
        })
    }

    /// Waits until the published snapshot satisfies `pred`. Every publish
    /// is followed by `SnapshotChanged`, so checking before each await
    /// never misses a change.
    fn wait_until(
        core: &CoreHandle,
        events: &EventReceiver,
        pred: impl Fn(&Snapshot) -> bool,
    ) -> Arc<Snapshot> {
        block_on(async {
            loop {
                let snapshot = core.snapshot();
                if pred(&snapshot) {
                    return snapshot;
                }
                if events.recv().await.is_err() {
                    let snapshot = core.snapshot();
                    assert!(pred(&snapshot), "engine stopped first: {snapshot:?}");
                    return snapshot;
                }
            }
        })
    }

    /// The next event, waiting under the hang guard.
    fn next_event(events: &EventReceiver) -> Event {
        block_on(events.recv()).unwrap()
    }

    /// Every event already queued.
    fn drain(events: &EventReceiver) -> Vec<Event> {
        let mut out = Vec::new();
        while let Ok(event) = events.try_recv() {
            out.push(event);
        }
        out
    }

    /// Reads events until the engine has stopped.
    fn wait_closed(events: &EventReceiver) {
        block_on(async { while events.recv().await.is_ok() {} });
    }

    /// Writes `bytes` to `path`, creating its directory.
    fn plant(path: &std::path::Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn trusted(n: u8) -> TrustedPeer {
        TrustedPeer {
            device_id: DeviceId([n; 32]),
            cert_fp: CertFingerprint([n ^ 0xff; 32]),
            name: format!("Peer {n}"),
            paired_unix_secs: NOW,
            remember_for_rooms: true,
        }
    }

    #[test]
    fn headless_corrupted_identity_waits_for_confirm_reset_command() {
        let dir = TestDir::new("corrupt-identity");
        let paths = dir.app_paths();
        let garbage = b"definitely not an identity file";
        plant(&paths.identity_bin(), garbage);

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let start = core.snapshot();
        assert!(start.identity_corrupted);
        assert_eq!(start.this_device.id, DeviceId([0; 32]));
        assert_eq!(start.this_device.fp_prefix, "");
        assert!(!start.this_device.name.is_empty());
        assert_eq!(start.notices, [Notice::IdentityCorrupted]);
        assert!(drain(&events).contains(&Event::Notice(Notice::IdentityCorrupted)));

        // Every room command is refused and nothing touches the file.
        core.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        core.send(Command::JoinRoom {
            target: RoomTarget::Address("192.168.1.20:47800".parse().unwrap()),
            code: Some(PairingCode::parse("123456").unwrap()),
        });
        core.send(Command::AnswerJoinRequest {
            device: DeviceId([3; 32]),
            allow: true,
            remember: true,
        });
        core.send(Command::LeaveRoom);
        core.send(Command::RemoveMember {
            device: DeviceId([3; 32]),
        });
        let refused = wait_until(&core, &events, |s| s.notices.len() == 6);
        assert!(
            refused
                .notices
                .iter()
                .all(|n| *n == Notice::IdentityCorrupted)
        );
        assert!(refused.identity_corrupted);
        assert_eq!(refused.room, RoomState::Idle);
        assert_eq!(fs::read(paths.identity_bin()).unwrap(), garbage);

        core.send(Command::ConfirmResetIdentity);
        let reset = wait_until(&core, &events, |s| !s.identity_corrupted);
        assert_ne!(reset.this_device.id, DeviceId([0; 32]));
        assert_eq!(reset.this_device.fp_prefix.len(), 8);
        let moved = paths.config_dir.join(format!("identity.bin.corrupt.{NOW}"));
        assert_eq!(fs::read(&moved).unwrap(), garbage);
        let stored = IdentityStore::new(
            paths.clone(),
            Arc::new(MemSecretStore),
            Arc::new(FakeClock::new(NOW)),
        )
        .load_or_create()
        .unwrap();
        assert_eq!(stored.device_id(), reset.this_device.id);
        assert_eq!(
            stored.cert_fingerprint().prefix_hex(),
            reset.this_device.fp_prefix
        );

        // Room commands now get past the identity check.
        core.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        let after = wait_until(&core, &events, |s| {
            s.notices.last() == Some(&Notice::NotYetAvailable)
        });
        // A second reset is ignored: the identity stays.
        core.send(Command::ConfirmResetIdentity);
        core.send(Command::SetSharingPaused(true));
        let settled = wait_until(&core, &events, |s| s.settings.sharing_paused);
        assert_eq!(settled.this_device, after.this_device);
        assert_eq!(settled.notices, after.notices);
    }

    #[test]
    fn snapshot_debug_redacts_host_pairing_code() {
        let mut snapshot = Snapshot::placeholder();
        snapshot.room = RoomState::Hosting;
        snapshot.host_pairing_code = Some(PairingCode::parse("135 791").unwrap());
        let text = format!("{snapshot:?}");
        assert!(
            text.contains("host_pairing_code: Some(<redacted>)"),
            "{text}"
        );
        assert!(text.contains("redacted"));
        assert!(
            !text.contains("135791") && !text.contains("135 791"),
            "{text}"
        );

        snapshot.host_pairing_code = None;
        assert!(format!("{snapshot:?}").contains("host_pairing_code: None"));

        // The join command carries the code too; its Debug hides it as well.
        let join = Command::JoinRoom {
            target: RoomTarget::Saved(yoink_proto::RoomId([1; 16])),
            code: Some(PairingCode::parse("135791").unwrap()),
        };
        let text = format!("{join:?}");
        assert!(
            text.contains("redacted") && !text.contains("135791"),
            "{text}"
        );
    }

    #[test]
    fn settings_commands_persist_and_survive_restart() {
        let dir = TestDir::new("settings");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let first = core.snapshot();
        assert!(!first.identity_corrupted);
        assert_ne!(first.this_device.id, DeviceId([0; 32]));
        assert!(first.notices.is_empty());
        assert_eq!(first.settings.device_name, default_device_name());
        assert_eq!(first.this_device.name, default_device_name());
        assert!(first.settings.close_to_tray);
        assert!(!first.settings.sharing_paused);
        assert!(first.settings.per_device.is_empty());

        let peer = DeviceId([7; 32]);
        let perms = DevicePermissions {
            allow_control: false,
            allow_clipboard: true,
            allow_files: false,
            allow_windows: true,
        };
        core.send(Command::UpdateDeviceName {
            name: "  Desk\u{202E} PC\n ".into(),
        });
        core.send(Command::UpdateDevicePermissions {
            device: peer,
            perms: perms.clone(),
        });
        core.send(Command::SetCloseToTray(false));
        core.send(Command::SetSharingPaused(true));
        // Commands run in order, so the last one landing means all did.
        let changed = wait_until(&core, &events, |s| s.settings.sharing_paused);
        assert_eq!(changed.settings.device_name, "Desk PC");
        assert_eq!(changed.this_device.name, "Desk PC");
        assert!(!changed.settings.close_to_tray);
        assert_eq!(
            changed.settings.per_device,
            BTreeMap::from([(peer, perms.clone())])
        );
        assert!(changed.notices.is_empty());
        assert_eq!(
            load_settings(&paths, &clock).unwrap().value,
            PersistedSettings {
                device_name: Some("Desk PC".into()),
                sharing_paused: true,
                close_to_tray: false,
                per_device: BTreeMap::from([(peer.to_hex(), perms)]),
            }
        );

        drop(core);
        wait_closed(&events);

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let again = core.snapshot();
        assert_eq!(again.settings, changed.settings);
        assert_eq!(again.this_device, changed.this_device);
        assert!(again.notices.is_empty());

        // Whitespace-only input goes back to the computer name.
        core.send(Command::UpdateDeviceName {
            name: " \t ".into(),
        });
        let reset = wait_until(&core, &events, |s| {
            s.settings.device_name == default_device_name()
        });
        assert_eq!(reset.this_device.name, default_device_name());
        assert_eq!(
            load_settings(&paths, &clock).unwrap().value.device_name,
            None
        );
    }

    #[test]
    fn corrupt_settings_file_raises_notice_and_uses_defaults() {
        let dir = TestDir::new("corrupt-settings");
        let paths = dir.app_paths();
        let bad = b"schema_version = 1\nclose_to_tray = [";
        plant(&paths.config_toml(), bad);

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let snapshot = core.snapshot();
        assert_eq!(snapshot.notices, [Notice::SettingsRecoveredFromCorruption]);
        assert!(drain(&events).contains(&Event::Notice(Notice::SettingsRecoveredFromCorruption)));
        assert!(snapshot.settings.close_to_tray);
        assert!(!snapshot.settings.sharing_paused);
        assert!(snapshot.settings.per_device.is_empty());
        assert_eq!(snapshot.settings.device_name, default_device_name());
        assert!(!snapshot.identity_corrupted);
        let moved = paths.config_dir.join(format!("config.toml.corrupt.{NOW}"));
        assert_eq!(fs::read(moved).unwrap(), bad);

        // The next change writes a fresh, valid file.
        core.send(Command::SetCloseToTray(false));
        wait_until(&core, &events, |s| !s.settings.close_to_tray);
        let loaded = load_settings(&paths, &FakeClock::new(NOW)).unwrap();
        assert_eq!(loaded.quarantined_corrupt, None);
        assert!(!loaded.value.close_to_tray);
    }

    #[test]
    fn blocked_config_dir_engine_still_runs_with_storage_notice() {
        let dir = TestDir::new("blocked");
        let paths = dir.app_paths();
        fs::write(&paths.config_dir, b"not a directory").unwrap();

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let start = core.snapshot();
        assert_eq!(start.notices, [Notice::StorageUnavailable]);
        assert!(!start.identity_corrupted);
        assert_eq!(start.this_device.id, DeviceId([0; 32]));
        assert_eq!(start.this_device.name, default_device_name());

        core.send(Command::UpdateDeviceName {
            name: "Blocked PC".into(),
        });
        core.send(Command::SetSharingPaused(true));
        let changed = wait_until(&core, &events, |s| s.settings.sharing_paused);
        // Kept in memory although nothing could be saved.
        assert_eq!(changed.settings.device_name, "Blocked PC");
        assert_eq!(changed.this_device.name, "Blocked PC");
        assert_eq!(changed.notices, vec![Notice::StorageUnavailable; 3]);

        // Without an identity, room commands are refused.
        core.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        let refused = wait_until(&core, &events, |s| s.notices.len() == 4);
        assert_eq!(refused.notices.last(), Some(&Notice::StorageUnavailable));
        assert_eq!(fs::read(&paths.config_dir).unwrap(), b"not a directory");
    }

    #[test]
    fn remove_trusted_device_updates_snapshot_and_trust_json() {
        let dir = TestDir::new("trust");
        let paths = dir.app_paths();
        let clock = FakeClock::new(NOW);
        let (mut trust, _) = TrustStore::load(&paths, &clock).unwrap();
        trust.upsert(trusted(1)).unwrap();
        trust.upsert(trusted(2)).unwrap();
        let mut settings = PersistedSettings::default();
        for n in [1, 2] {
            settings
                .per_device
                .insert(DeviceId([n; 32]).to_hex(), DevicePermissions::default());
        }
        save_settings(&paths, &settings).unwrap();

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let start = core.snapshot();
        assert_eq!(start.trusted_peers, [trusted(1), trusted(2)]);
        assert_eq!(start.settings.per_device.len(), 2);

        core.send(Command::RemoveTrustedDevice {
            device: DeviceId([1; 32]),
        });
        let removed = wait_until(&core, &events, |s| s.trusted_peers.len() == 1);
        assert_eq!(removed.trusted_peers, [trusted(2)]);
        assert_eq!(
            removed.settings.per_device.keys().collect::<Vec<_>>(),
            [&DeviceId([2; 32])]
        );
        assert_eq!(
            TrustStore::load(&paths, &clock).unwrap().0.list(),
            [trusted(2)]
        );
        let saved = load_settings(&paths, &clock).unwrap().value;
        assert_eq!(
            saved.per_device.keys().collect::<Vec<_>>(),
            [&DeviceId([2; 32]).to_hex()]
        );

        // Forgetting an unknown device changes nothing and raises nothing.
        core.send(Command::RemoveTrustedDevice {
            device: DeviceId([9; 32]),
        });
        core.send(Command::SetSharingPaused(true));
        let settled = wait_until(&core, &events, |s| s.settings.sharing_paused);
        assert_eq!(settled.trusted_peers, [trusted(2)]);
        assert!(settled.notices.is_empty());
    }

    #[test]
    fn notices_are_capped_and_dismissable() {
        let dir = TestDir::new("notices");
        let paths = dir.app_paths();
        plant(&paths.config_toml(), b"not = [valid");

        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        assert_eq!(
            core.snapshot().notices,
            [Notice::SettingsRecoveredFromCorruption]
        );
        drain(&events);

        // Dismissing removes exactly the given index.
        core.send(Command::CreateRoom {
            name: "Desk".into(),
        });
        core.send(Command::DismissNotice { index: 1 });
        core.send(Command::SetSharingPaused(true));
        let dismissed = wait_until(&core, &events, |s| s.settings.sharing_paused);
        assert_eq!(dismissed.notices, [Notice::SettingsRecoveredFromCorruption]);

        // Past the cap the oldest notice goes first. Events of earlier
        // commands were all sent before the barrier's snapshot appeared.
        drain(&events);
        for _ in 0..MAX_NOTICES {
            core.send(Command::CreateRoom {
                name: "Desk".into(),
            });
        }
        // Each notice is also raised as an event, sent after its snapshot.
        let mut raised = 0;
        while raised < MAX_NOTICES {
            if next_event(&events) == Event::Notice(Notice::NotYetAvailable) {
                raised += 1;
            }
        }
        let capped = core.snapshot();
        assert_eq!(capped.notices, vec![Notice::NotYetAvailable; MAX_NOTICES]);

        // Out of range is ignored; in range removes one.
        core.send(Command::DismissNotice { index: MAX_NOTICES });
        core.send(Command::DismissNotice { index: 99 });
        core.send(Command::DismissNotice { index: 0 });
        core.send(Command::SetSharingPaused(false));
        let settled = wait_until(&core, &events, |s| !s.settings.sharing_paused);
        assert_eq!(settled.notices.len(), MAX_NOTICES - 1);
    }

    #[test]
    fn engine_thread_exits_when_all_handles_dropped() {
        let dir = TestDir::new("exit");
        let paths = dir.app_paths();
        let core = CoreHandle::spawn_with(config(&paths));
        let events = core.events();
        let clone = core.clone();
        drop(core);

        // One live handle keeps the engine running.
        clone.send(Command::SetSharingPaused(true));
        wait_until(&clone, &events, |s| s.settings.sharing_paused);

        drop(clone);
        wait_closed(&events);
        assert_eq!(events.try_recv(), Err(TryRecvEventError::Closed));
    }
}
