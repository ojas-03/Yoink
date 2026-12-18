//! The trust store: certificate fingerprints of paired peers, pinned so
//! that only those devices can connect on the `yoink/1` protocol.
//!
//! Stored in `trust.json` as `{"schema_version":1,"peers":[...]}`, written
//! atomically. Disk is untrusted input (I8): the file is size-bounded and
//! checked against the limits below on load, and a file that cannot be
//! used is moved aside and the store starts empty; the caller tells the
//! user, using the returned path. Every change is written to disk before
//! it is applied in memory, so a failed write changes nothing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use yoink_platform::{
    AppPaths, Clock, PersistenceError, atomic_write, quarantine_corrupt_file, read_bounded,
};
use yoink_proto::{
    CertFingerprint, DEFAULT_DEVICE_NAME, DeviceId, MAX_NAME_CHARS, sanitize_name_or_default,
};

/// The `trust.json` format version this build reads and writes.
pub const TRUST_SCHEMA_VERSION: u32 = 1;

/// The most paired devices kept. Far more than anyone pairs in practice
/// (rooms hold five devices), while keeping the file and the pin checks
/// small.
pub const MAX_TRUSTED_PEERS: usize = 256;

/// The largest trust file that is read. A full store is well under
/// 100 KiB; the cap stops a damaged or planted file from making the app
/// allocate without bound (I8 applied to disk input).
pub const MAX_TRUST_FILE_BYTES: u64 = 1024 * 1024;

/// The version key at the top of the file.
const SCHEMA_VERSION_KEY: &str = "schema_version";

/// A device this one has paired with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedPeer {
    /// The peer's device id.
    pub device_id: DeviceId,
    /// The peer's certificate fingerprint, pinned for `yoink/1`.
    pub cert_fp: CertFingerprint,
    /// The peer's display name, sanitised.
    pub name: String,
    /// When the pairing happened, in UNIX seconds.
    pub paired_unix_secs: u64,
    /// The user chose to keep trusting this peer for future rooms.
    pub remember_for_rooms: bool,
}

/// The paired devices, kept in memory and mirrored to `trust.json`.
#[derive(Debug)]
pub struct TrustStore {
    /// The `trust.json` file.
    path: PathBuf,
    /// The paired devices by id.
    peers: BTreeMap<DeviceId, TrustedPeer>,
}

impl TrustStore {
    /// Loads `trust.json`. A missing file gives an empty store. A file
    /// that is oversized, not valid JSON, from another schema version or
    /// over the limits is moved aside and gives an empty store plus the
    /// path it was moved to, which the caller must show the user. Other
    /// I/O failures are returned.
    pub fn load(
        paths: &AppPaths,
        clock: &dyn Clock,
    ) -> Result<(Self, Option<PathBuf>), PersistenceError> {
        let path = paths.trust_json();
        let parsed = match read_bounded(&path, MAX_TRUST_FILE_BYTES) {
            Ok(None) => Ok(BTreeMap::new()),
            Ok(Some(bytes)) => parse_trust_file(&bytes),
            Err(PersistenceError::TooLarge { .. }) => Err("over the size limit"),
            Err(e) => return Err(e),
        };
        let (peers, moved) = match parsed {
            Ok(peers) => (peers, None),
            Err(reason) => {
                let moved = quarantine_corrupt_file(&path, clock.unix_secs())?;
                tracing::warn!(
                    moved_to = %moved.display(),
                    reason,
                    "unusable trust store moved aside; starting with no paired devices"
                );
                (BTreeMap::new(), Some(moved))
            }
        };
        Ok((Self { path, peers }, moved))
    }

    /// Adds `peer`, or replaces the entry with the same device id. The
    /// name is sanitised first. A new id when the store already holds
    /// [`MAX_TRUSTED_PEERS`] is refused with
    /// [`PersistenceError::Serialize`]. Nothing changes if the write fails.
    pub fn upsert(&mut self, mut peer: TrustedPeer) -> Result<(), PersistenceError> {
        peer.name = sanitize_name_or_default(&peer.name, DEFAULT_DEVICE_NAME);
        if !self.peers.contains_key(&peer.device_id) && self.peers.len() >= MAX_TRUSTED_PEERS {
            return Err(PersistenceError::Serialize(
                "trust store is full".to_owned(),
            ));
        }
        let mut next = self.peers.clone();
        next.insert(peer.device_id, peer);
        write_trust_file(&self.path, &next)?;
        self.peers = next;
        Ok(())
    }

    /// Removes the peer with `device_id`. Returns `Ok(false)`, writing
    /// nothing, if it was not there. Nothing changes if the write fails.
    pub fn remove(&mut self, device_id: &DeviceId) -> Result<bool, PersistenceError> {
        if !self.peers.contains_key(device_id) {
            return Ok(false);
        }
        let mut next = self.peers.clone();
        next.remove(device_id);
        write_trust_file(&self.path, &next)?;
        self.peers = next;
        Ok(true)
    }

    /// The peer with `device_id`, if paired.
    pub fn get(&self, device_id: &DeviceId) -> Option<&TrustedPeer> {
        self.peers.get(device_id)
    }

    /// Whether some paired peer has the certificate fingerprint `fp`.
    pub fn is_fingerprint_pinned(&self, fp: &CertFingerprint) -> bool {
        self.peers.values().any(|peer| peer.cert_fp == *fp)
    }

    /// Every paired peer, sorted by device id.
    pub fn list(&self) -> Vec<TrustedPeer> {
        self.peers.values().cloned().collect()
    }
}

/// Writes `peers` to `path` atomically in the current format.
fn write_trust_file(
    path: &Path,
    peers: &BTreeMap<DeviceId, TrustedPeer>,
) -> Result<(), PersistenceError> {
    /// The on-disk shape of `trust.json`.
    #[derive(Serialize)]
    struct TrustFile<'a> {
        schema_version: u32,
        peers: Vec<&'a TrustedPeer>,
    }

    let file = TrustFile {
        schema_version: TRUST_SCHEMA_VERSION,
        peers: peers.values().collect(),
    };
    let bytes = serde_json::to_vec_pretty(&file)
        .map_err(|_| PersistenceError::Serialize("trust store could not be encoded".into()))?;
    atomic_write(path, &bytes)
}

/// Parses and checks the bytes of `trust.json`. Parser messages are
/// dropped because they quote the file; the error is a fixed reason.
fn parse_trust_file(bytes: &[u8]) -> Result<BTreeMap<DeviceId, TrustedPeer>, &'static str> {
    /// The on-disk shape of `trust.json`.
    #[derive(Deserialize)]
    struct TrustFile {
        peers: Vec<TrustedPeer>,
    }

    let json: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| "not valid JSON")?;
    match json.get(SCHEMA_VERSION_KEY).map(serde_json::Value::as_u64) {
        Some(Some(v)) if v == u64::from(TRUST_SCHEMA_VERSION) => {}
        Some(Some(v)) if v > u64::from(TRUST_SCHEMA_VERSION) => {
            return Err("schema version from a newer Yoink");
        }
        _ => return Err("missing or invalid schema version"),
    }
    let file: TrustFile = serde_json::from_value(json).map_err(|_| "wrong field types")?;
    if file.peers.len() > MAX_TRUSTED_PEERS {
        return Err("too many trusted peers");
    }
    let mut peers = BTreeMap::new();
    for mut peer in file.peers {
        if peer.name.chars().count() > MAX_NAME_CHARS {
            return Err("a peer name is too long");
        }
        // The file may have been edited by hand; names reach the UI.
        peer.name = sanitize_name_or_default(&peer.name, DEFAULT_DEVICE_NAME);
        if peers.insert(peer.device_id, peer).is_some() {
            return Err("duplicate device id");
        }
    }
    Ok(peers)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::fs;
    use std::path::Path;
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
            let dir = std::env::temp_dir().join(format!(
                "yoink-net-trust-test-{}-{n}-{label}",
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

    /// The names of every entry in `dir`, sorted.
    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A distinct device id for each `n` up to `u16::MAX`.
    fn device(n: u16) -> DeviceId {
        let mut bytes = [0u8; 32];
        bytes[..2].copy_from_slice(&n.to_be_bytes());
        DeviceId(bytes)
    }

    fn peer(n: u16, name: &str) -> TrustedPeer {
        let mut fp = [0xffu8; 32];
        fp[..2].copy_from_slice(&n.to_be_bytes());
        TrustedPeer {
            device_id: device(n),
            cert_fp: CertFingerprint(fp),
            name: name.to_string(),
            paired_unix_secs: NOW + u64::from(n),
            remember_for_rooms: n.is_multiple_of(2),
        }
    }

    fn load(paths: &AppPaths) -> (TrustStore, Option<PathBuf>) {
        TrustStore::load(paths, &FakeClock::new(NOW)).unwrap()
    }

    /// A `trust.json` body with the given version and peers.
    fn trust_json(version: u32, peers: &[TrustedPeer]) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "schema_version": version,
            "peers": peers,
        }))
        .unwrap()
    }

    #[test]
    fn add_list_remove_persists_across_reload() {
        let dir = TestDir::new("roundtrip");
        let paths = dir.app_paths();
        let (mut store, moved) = load(&paths);
        assert_eq!(moved, None);
        assert!(store.list().is_empty());

        // Removing from an empty store writes nothing.
        assert!(!store.remove(&device(1)).unwrap());
        assert!(!paths.config_dir.exists());

        store.upsert(peer(2, "OJAS_PREDATOR")).unwrap();
        store.upsert(peer(1, "\u{202E}Evil\nPC")).unwrap();
        store.upsert(peer(3, " \t")).unwrap();
        let listed = store.list();
        assert_eq!(
            listed.iter().map(|p| p.device_id).collect::<Vec<_>>(),
            [device(1), device(2), device(3)]
        );
        // Names are sanitised on the way in.
        assert_eq!(listed[0].name, "Evil PC");
        assert_eq!(listed[1].name, "OJAS_PREDATOR");
        assert_eq!(listed[2].name, DEFAULT_DEVICE_NAME);
        assert_eq!(store.get(&device(2)), Some(&listed[1]));
        assert_eq!(store.get(&device(9)), None);
        assert_eq!(entries(&paths.config_dir), ["trust.json"]);

        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(paths.trust_json()).unwrap()).unwrap();
        assert_eq!(json["schema_version"], TRUST_SCHEMA_VERSION);
        assert_eq!(json["peers"].as_array().unwrap().len(), 3);

        let (reloaded, moved) = load(&paths);
        assert_eq!(moved, None);
        assert_eq!(reloaded.list(), listed);

        // Upserting a known id replaces it.
        let mut renamed = peer(2, "Desk PC");
        renamed.remember_for_rooms = true;
        store.upsert(renamed.clone()).unwrap();
        assert_eq!(store.list().len(), 3);
        assert_eq!(store.get(&device(2)), Some(&renamed));

        assert!(store.remove(&device(1)).unwrap());
        assert!(!store.remove(&device(1)).unwrap());
        let (reloaded, _) = load(&paths);
        assert_eq!(
            reloaded.list(),
            [
                renamed,
                TrustedPeer {
                    name: DEFAULT_DEVICE_NAME.to_string(),
                    ..peer(3, "")
                }
            ]
        );
        assert_eq!(entries(&paths.config_dir), ["trust.json"]);
    }

    #[test]
    fn corrupt_trust_json_quarantines_and_starts_empty() {
        let max: Vec<TrustedPeer> = (0..256).map(|n| peer(n, "peer")).collect();
        let over: Vec<TrustedPeer> = (0..257).map(|n| peer(n, "peer")).collect();
        let long_name = TrustedPeer {
            name: "x".repeat(MAX_NAME_CHARS + 1),
            ..peer(1, "")
        };
        let duplicate = TrustedPeer {
            name: "again".to_string(),
            ..peer(1, "")
        };
        let mut oversized = trust_json(1, &[]);
        oversized.resize(1024 * 1024 + 1, b' ');

        // Exactly at the limits loads.
        let dir = TestDir::new("at-limits");
        let paths = dir.app_paths();
        fs::create_dir_all(&paths.config_dir).unwrap();
        let at_limit = TrustedPeer {
            name: "x".repeat(MAX_NAME_CHARS),
            ..peer(0, "")
        };
        let mut boundary = max.clone();
        boundary[0] = at_limit;
        fs::write(paths.trust_json(), trust_json(1, &boundary)).unwrap();
        let (store, moved) = load(&paths);
        assert_eq!(moved, None);
        assert_eq!(store.list(), boundary);

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("bad JSON", b"{ not json".to_vec()),
            ("not UTF-8", vec![0xff, 0xfe, 0x00]),
            ("empty", Vec::new()),
            ("future version", trust_json(2, &[])),
            ("version zero", trust_json(0, &[])),
            ("missing version", br#"{"peers":[]}"#.to_vec()),
            (
                "wrong field types",
                br#"{"schema_version":1,"peers":{}}"#.to_vec(),
            ),
            (
                "bad device id",
                br#"{"schema_version":1,"peers":[{"device_id":"zz"}]}"#.to_vec(),
            ),
            ("257 peers", trust_json(1, &over)),
            ("overlong name", trust_json(1, &[peer(0, "ok"), long_name])),
            (
                "duplicate ids",
                trust_json(1, &[peer(1, "first"), duplicate]),
            ),
            ("oversized", oversized),
        ];
        for (label, bytes) in cases {
            let dir = TestDir::new("corrupt");
            let paths = dir.app_paths();
            fs::create_dir_all(&paths.config_dir).unwrap();
            fs::write(paths.trust_json(), &bytes).unwrap();
            let (mut store, moved) = load(&paths);
            let moved = moved.unwrap_or_else(|| panic!("{label}: not quarantined"));
            assert_eq!(
                moved,
                paths.config_dir.join(format!("trust.json.corrupt.{NOW}")),
                "{label}"
            );
            assert_eq!(fs::read(&moved).unwrap(), bytes, "{label}");
            assert!(!paths.trust_json().exists(), "{label}");
            assert!(store.list().is_empty(), "{label}");

            // The empty store is usable straight away.
            store.upsert(peer(7, "fresh")).unwrap();
            let (reloaded, moved) = load(&paths);
            assert_eq!(moved, None, "{label}");
            assert_eq!(reloaded.list(), [peer(7, "fresh")], "{label}");
        }

        // An unreadable path is an I/O error, not corruption.
        let dir = TestDir::new("is-dir");
        let paths = dir.app_paths();
        fs::create_dir_all(paths.trust_json()).unwrap();
        assert!(matches!(
            TrustStore::load(&paths, &FakeClock::new(NOW)),
            Err(PersistenceError::Io { .. })
        ));
        assert!(paths.trust_json().is_dir());
    }

    #[test]
    fn failed_write_leaves_memory_unchanged() {
        let dir = TestDir::new("blocked");
        let paths = dir.app_paths();
        let (mut store, _) = load(&paths);
        store.upsert(peer(1, "kept")).unwrap();
        let before = store.list();

        // Replace the config directory with a regular file.
        fs::remove_dir_all(&paths.config_dir).unwrap();
        fs::write(&paths.config_dir, b"a regular file").unwrap();

        assert!(matches!(
            store.upsert(peer(2, "new")),
            Err(PersistenceError::Io { .. })
        ));
        assert!(matches!(
            store.upsert(peer(1, "renamed")),
            Err(PersistenceError::Io { .. })
        ));
        assert!(matches!(
            store.remove(&device(1)),
            Err(PersistenceError::Io { .. })
        ));
        assert_eq!(store.list(), before);
        assert!(store.is_fingerprint_pinned(&before[0].cert_fp));
        assert_eq!(fs::read(&paths.config_dir).unwrap(), b"a regular file");

        // A full store refuses a new id without writing, but still
        // accepts updates to a known one.
        let dir = TestDir::new("full");
        let paths = dir.app_paths();
        let (mut store, _) = load(&paths);
        for n in 0..u16::try_from(MAX_TRUSTED_PEERS).unwrap() {
            store.upsert(peer(n, "peer")).unwrap();
        }
        let file_before = fs::read(paths.trust_json()).unwrap();
        match store.upsert(peer(1000, "one too many")) {
            Err(PersistenceError::Serialize(reason)) => assert_eq!(reason, "trust store is full"),
            other => panic!("expected Serialize, got {other:?}"),
        }
        assert_eq!(store.list().len(), MAX_TRUSTED_PEERS);
        assert_eq!(store.get(&device(1000)), None);
        assert_eq!(fs::read(paths.trust_json()).unwrap(), file_before);
        store.upsert(peer(5, "renamed")).unwrap();
        assert_eq!(store.get(&device(5)).unwrap().name, "renamed");
    }

    #[test]
    fn is_fingerprint_pinned_tracks_upsert_and_remove() {
        let dir = TestDir::new("pinned");
        let paths = dir.app_paths();
        let (mut store, _) = load(&paths);
        let first = peer(1, "laptop");
        assert!(!store.is_fingerprint_pinned(&first.cert_fp));

        store.upsert(first.clone()).unwrap();
        assert!(store.is_fingerprint_pinned(&first.cert_fp));
        assert!(!store.is_fingerprint_pinned(&peer(2, "").cert_fp));

        // Re-pairing with a new certificate unpins the old fingerprint.
        let rekeyed = TrustedPeer {
            cert_fp: CertFingerprint([0x42; 32]),
            ..first.clone()
        };
        store.upsert(rekeyed.clone()).unwrap();
        assert!(!store.is_fingerprint_pinned(&first.cert_fp));
        assert!(store.is_fingerprint_pinned(&rekeyed.cert_fp));

        let (reloaded, _) = load(&paths);
        assert!(reloaded.is_fingerprint_pinned(&rekeyed.cert_fp));
        assert!(!reloaded.is_fingerprint_pinned(&first.cert_fp));

        assert!(store.remove(&first.device_id).unwrap());
        assert!(!store.is_fingerprint_pinned(&rekeyed.cert_fp));
        let (reloaded, _) = load(&paths);
        assert!(!reloaded.is_fingerprint_pinned(&rekeyed.cert_fp));
    }
}
