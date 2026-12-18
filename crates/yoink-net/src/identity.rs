//! Device identity: the device key pair, its self-signed certificate, the
//! `DeviceId` derived from the public key, and encrypted storage of the
//! private key through a `SecretStore`.
//!
//! The identity lives in `identity.bin`: the magic `YNKI`, a little-endian
//! `u16` schema version, then the [`SecretStore`]-protected postcard
//! encoding of the certificate, the PKCS#8 private key and the creation
//! time. A file that exists but cannot be used is never replaced behind
//! the user's back: [`IdentityStore::load_or_create`] reports it as
//! [`IdentityError::Corrupted`] and only
//! [`IdentityStore::confirm_reset_corrupted`], called after the user agrees,
//! moves it aside and makes a new identity (a new identity means every
//! peer has to pair again). Private key bytes never appear in `Debug`
//! output, logs or error messages (invariant I6).

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256, PublicKeyData as _};
use serde::{Deserialize, Serialize};
use yoink_platform::{
    AppPaths, Clock, PersistenceError, SecretStore, SecretStoreError, atomic_write,
    quarantine_corrupt_file, read_bounded,
};
use yoink_proto::{CertFingerprint, DEFAULT_DEVICE_NAME, DeviceId, MAX_NAME_CHARS, sanitize_name};

/// Marks a Yoink identity file, so a stray or foreign file is recognised
/// before anything is decrypted.
const IDENTITY_MAGIC: [u8; 4] = *b"YNKI";

/// The identity file format version this build reads and writes.
const IDENTITY_SCHEMA_VERSION: u16 = 1;

/// Bytes before the protected payload: the magic and the version.
const IDENTITY_HEADER_LEN: usize = IDENTITY_MAGIC.len() + std::mem::size_of::<u16>();

/// The largest identity file that is read. A P-256 certificate and key are
/// well under 2 KiB even after encryption; the cap stops a damaged or
/// planted file from making the app allocate without bound (I8).
pub const MAX_IDENTITY_FILE_BYTES: u64 = 64 * 1024;

/// The DNS name in the device certificate. Peers pin the certificate by
/// fingerprint and never check names, so one fixed name serves everyone
/// and reveals nothing about the device.
const CERT_SUBJECT_ALT_NAME: &str = "yoink.local";

/// Why the device identity could not be loaded or created. Messages name
/// paths and short reasons only, never key bytes.
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    /// The identity file exists but cannot be used. It has not been
    /// changed; the user must agree to
    /// [`IdentityStore::confirm_reset_corrupted`] before a new identity
    /// replaces it.
    #[error("identity file at {path} is corrupted or unreadable")]
    Corrupted {
        /// The unusable identity file.
        path: PathBuf,
    },

    /// Generating the key pair or certificate failed. Holds the `rcgen`
    /// error text only.
    #[error("certificate generation failed: {0}")]
    CertGen(String),

    /// Reading or writing the identity file failed for a reason other than
    /// its content, such as permissions.
    #[error("persistence error: {0}")]
    Persistence(#[from] PersistenceError),

    /// The secret store could not protect the identity for saving.
    #[error("secret store error: {0}")]
    Secret(#[from] SecretStoreError),
}

/// This device's key pair and self-signed certificate.
///
/// Not `Clone`, so the private key exists in as few places as possible;
/// its bytes are overwritten with zeros when the value is dropped.
pub struct DeviceIdentity {
    /// SHA-256 of the public key (SPKI DER).
    device_id: DeviceId,
    /// SHA-256 of `cert_der`.
    cert_fp: CertFingerprint,
    /// The self-signed certificate, DER encoded.
    cert_der: Vec<u8>,
    /// The private key, PKCS#8 DER encoded. Secret.
    key_pkcs8_der: Vec<u8>,
    /// When the identity was generated, in UNIX seconds.
    created_unix_secs: u64,
}

impl DeviceIdentity {
    /// Generates a new P-256 key pair and a self-signed certificate for it.
    /// `clock` gives the creation time that is stored with it.
    pub fn generate(clock: &dyn Clock) -> Result<Self, IdentityError> {
        let cert_gen = |e: rcgen::Error| IdentityError::CertGen(e.to_string());
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(cert_gen)?;
        let params =
            CertificateParams::new(vec![CERT_SUBJECT_ALT_NAME.to_owned()]).map_err(cert_gen)?;
        let cert = params.self_signed(&key_pair).map_err(cert_gen)?;
        Ok(Self::from_parts(
            &key_pair.subject_public_key_info(),
            cert.der().to_vec(),
            key_pair.serialize_der(),
            clock.unix_secs(),
        ))
    }

    /// Builds an identity, deriving both ids from the key and certificate.
    fn from_parts(
        spki_der: &[u8],
        cert_der: Vec<u8>,
        key_pkcs8_der: Vec<u8>,
        created_unix_secs: u64,
    ) -> Self {
        Self {
            device_id: DeviceId(sha256(spki_der)),
            cert_fp: CertFingerprint(sha256(&cert_der)),
            cert_der,
            key_pkcs8_der,
            created_unix_secs,
        }
    }

    /// Builds an identity from a decoded record after checking that the
    /// key parses, is P-256 and belongs to the certificate. Ids are
    /// recomputed, never taken from disk. The error is a short reason.
    fn from_record(mut record: IdentityRecordV1) -> Result<Self, &'static str> {
        let key_pair = KeyPair::try_from(record.key_pkcs8_der.as_slice())
            .map_err(|_| "private key does not parse")?;
        if key_pair.algorithm() != &PKCS_ECDSA_P256_SHA256 {
            return Err("private key is not P-256");
        }
        let spki = key_pair.subject_public_key_info();
        // rcgen cannot parse certificates here, but a DER certificate holds
        // its subject's SPKI as one contiguous run of bytes.
        if spki.is_empty() || !record.cert_der.windows(spki.len()).any(|w| w == spki) {
            return Err("certificate does not match the private key");
        }
        Ok(Self::from_parts(
            &spki,
            std::mem::take(&mut record.cert_der),
            std::mem::take(&mut record.key_pkcs8_der),
            record.created_unix_secs,
        ))
    }

    /// This device's id: the SHA-256 of its public key.
    pub fn device_id(&self) -> DeviceId {
        self.device_id
    }

    /// The SHA-256 of the certificate, which peers pin.
    pub fn cert_fingerprint(&self) -> CertFingerprint {
        self.cert_fp
    }

    /// The self-signed certificate, DER encoded.
    pub fn cert_der(&self) -> &[u8] {
        &self.cert_der
    }

    /// The private key, PKCS#8 DER encoded, for the TLS configuration.
    ///
    /// SECRET: must never be logged, printed, sent or stored anywhere but
    /// through a [`SecretStore`] (invariant I6).
    pub fn key_pkcs8_der(&self) -> &[u8] {
        &self.key_pkcs8_der
    }

    /// When this identity was generated, in UNIX seconds.
    pub fn created_unix_secs(&self) -> u64 {
        self.created_unix_secs
    }

    /// Overwrites the private key bytes with zeros.
    fn wipe_key(&mut self) {
        wipe(&mut self.key_pkcs8_der);
    }
}

impl fmt::Debug for DeviceIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("device_id", &self.device_id)
            .field("cert_fp", &self.cert_fp)
            .field("cert_der_len", &self.cert_der.len())
            .field("key", &format_args!("<redacted>"))
            .finish()
    }
}

impl Drop for DeviceIdentity {
    /// Best effort: zeroes the key bytes this value owns. Copies made by
    /// the allocator on growth, by `rcgen` or by the OS are out of reach
    /// without `unsafe` or an extra crate.
    fn drop(&mut self) {
        self.wipe_key();
    }
}

/// The plaintext inside `identity.bin`, schema version 1.
#[derive(Serialize, Deserialize)]
struct IdentityRecordV1 {
    /// The self-signed certificate, DER encoded.
    cert_der: Vec<u8>,
    /// The private key, PKCS#8 DER encoded. Secret.
    key_pkcs8_der: Vec<u8>,
    /// When the identity was generated, in UNIX seconds.
    created_unix_secs: u64,
}

impl fmt::Debug for IdentityRecordV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdentityRecordV1")
            .field("cert_der_len", &self.cert_der.len())
            .field("key", &format_args!("<redacted>"))
            .field("created_unix_secs", &self.created_unix_secs)
            .finish()
    }
}

impl Drop for IdentityRecordV1 {
    /// Best effort, as for [`DeviceIdentity`].
    fn drop(&mut self) {
        wipe(&mut self.key_pkcs8_der);
    }
}

/// Overwrites `bytes` with zeros. `black_box` keeps the compiler from
/// dropping the writes as dead stores before the memory is freed; without
/// `unsafe` volatile writes this is best effort.
fn wipe(bytes: &mut [u8]) {
    bytes.fill(0);
    std::hint::black_box(bytes);
}

/// The SHA-256 of `data`.
fn sha256(data: &[u8]) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0u8; 32];
    // A SHA-256 digest is always 32 bytes, so every byte is filled.
    for (o, d) in out.iter_mut().zip(digest.as_ref()) {
        *o = *d;
    }
    out
}

/// Loads, creates and resets this device's identity file.
pub struct IdentityStore {
    /// Where `identity.bin` lives.
    paths: AppPaths,
    /// Encrypts the identity at rest.
    secrets: Arc<dyn SecretStore>,
    /// Timestamps new identities and quarantined files.
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for IdentityStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IdentityStore")
            .field("paths", &self.paths)
            .finish_non_exhaustive()
    }
}

impl IdentityStore {
    /// A store for `paths.identity_bin()`. Touches no files.
    pub fn new(paths: AppPaths, secrets: Arc<dyn SecretStore>, clock: Arc<dyn Clock>) -> Self {
        Self {
            paths,
            secrets,
            clock,
        }
    }

    /// Loads the identity, or generates and saves one if there is no
    /// identity file yet (first run).
    ///
    /// A file that exists but is oversized, has the wrong magic or
    /// version, fails to decrypt or decode, or holds a key that does not
    /// match its certificate gives [`IdentityError::Corrupted`] and is left
    /// exactly as it was. Other I/O failures give
    /// [`IdentityError::Persistence`]. Nothing here ever replaces an
    /// existing file.
    pub fn load_or_create(&self) -> Result<DeviceIdentity, IdentityError> {
        let path = self.paths.identity_bin();
        let reason = match read_bounded(&path, MAX_IDENTITY_FILE_BYTES) {
            // Yoink runs as a single instance, so nothing else creates the
            // file between this read and the write below.
            Ok(None) => return self.create(),
            Ok(Some(bytes)) => match decode_identity_file(&bytes, self.secrets.as_ref()) {
                Ok(identity) => return Ok(identity),
                Err(reason) => reason,
            },
            Err(PersistenceError::TooLarge { .. }) => "over the size limit",
            Err(e) => return Err(e.into()),
        };
        tracing::warn!(
            path = %path.display(),
            reason,
            "identity file is unusable; waiting for the user to confirm a reset"
        );
        Err(IdentityError::Corrupted { path })
    }

    /// Moves an existing identity file aside to
    /// `identity.bin.corrupt.<unix secs>` and generates and saves a new
    /// identity. Call only after the user agrees: peers paired with the
    /// old identity must pair again. Returns the new identity and where
    /// the old file went, if there was one.
    pub fn confirm_reset_corrupted(
        &self,
    ) -> Result<(DeviceIdentity, Option<PathBuf>), IdentityError> {
        let path = self.paths.identity_bin();
        let exists = path
            .try_exists()
            .map_err(|source: io::Error| PersistenceError::Io {
                path: path.clone(),
                source,
            })?;
        let moved = if exists {
            let moved = quarantine_corrupt_file(&path, self.clock.unix_secs())?;
            tracing::warn!(moved_to = %moved.display(), "identity file moved aside at the user's request");
            Some(moved)
        } else {
            None
        };
        Ok((self.create()?, moved))
    }

    /// Generates a new identity and writes it to the identity file.
    fn create(&self) -> Result<DeviceIdentity, IdentityError> {
        let identity = DeviceIdentity::generate(self.clock.as_ref())?;
        let bytes = encode_identity_file(&identity, self.secrets.as_ref())?;
        atomic_write(&self.paths.identity_bin(), &bytes)?;
        tracing::info!(device = %identity.device_id.short_hex(), "created a new device identity");
        Ok(identity)
    }
}

/// The full identity file for `identity`: header, then the protected
/// record.
fn encode_identity_file(
    identity: &DeviceIdentity,
    secrets: &dyn SecretStore,
) -> Result<Vec<u8>, IdentityError> {
    let record = IdentityRecordV1 {
        cert_der: identity.cert_der.clone(),
        key_pkcs8_der: identity.key_pkcs8_der.clone(),
        created_unix_secs: identity.created_unix_secs,
    };
    let mut plaintext = postcard::to_allocvec(&record).map_err(|_| {
        PersistenceError::Serialize("identity record could not be encoded".to_owned())
    })?;
    let protected = secrets.protect(&plaintext);
    wipe(&mut plaintext);
    let protected = protected?;
    let mut bytes = Vec::with_capacity(IDENTITY_HEADER_LEN + protected.len());
    bytes.extend_from_slice(&IDENTITY_MAGIC);
    bytes.extend_from_slice(&IDENTITY_SCHEMA_VERSION.to_le_bytes());
    bytes.extend_from_slice(&protected);
    Ok(bytes)
}

/// Checks and decodes the bytes of an identity file. The error is a short
/// reason for the log, never file content.
fn decode_identity_file(
    bytes: &[u8],
    secrets: &dyn SecretStore,
) -> Result<DeviceIdentity, &'static str> {
    let rest = bytes.strip_prefix(&IDENTITY_MAGIC).ok_or("wrong magic")?;
    let (version, protected) = rest.split_first_chunk::<2>().ok_or("truncated header")?;
    if u16::from_le_bytes(*version) != IDENTITY_SCHEMA_VERSION {
        return Err("unsupported schema version");
    }
    let mut plaintext = secrets
        .unprotect(protected)
        .map_err(|_| "could not be decrypted")?;
    // `from_bytes` would ignore trailing bytes; a valid file has none.
    let record = match postcard::take_from_bytes::<IdentityRecordV1>(&plaintext) {
        Ok((record, [])) => Ok(record),
        Ok(_) => Err("trailing bytes after the record"),
        Err(_) => Err("record does not decode"),
    };
    wipe(&mut plaintext);
    DeviceIdentity::from_record(record?)
}

/// The name this device shows to peers by default: the Windows computer
/// name, falling back to `HOSTNAME`, sanitised. Never empty.
pub fn default_device_name() -> String {
    let computername = std::env::var_os("COMPUTERNAME").map(|v| v.to_string_lossy().into_owned());
    let hostname = std::env::var_os("HOSTNAME").map(|v| v.to_string_lossy().into_owned());
    device_name_from(computername.as_deref(), hostname.as_deref())
}

/// The first of `computername` and `hostname` that is non-empty after
/// sanitising (at most [`MAX_NAME_CHARS`] characters, controls and bidi
/// overrides removed, underscores kept), or [`DEFAULT_DEVICE_NAME`].
pub fn device_name_from(computername: Option<&str>, hostname: Option<&str>) -> String {
    [computername, hostname]
        .into_iter()
        .flatten()
        .map(|raw| sanitize_name(raw, MAX_NAME_CHARS))
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| DEFAULT_DEVICE_NAME.to_owned())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use yoink_testkit::{FakeClock, MemSecretStore};

    /// The wall-clock time every test clock starts at.
    const NOW: u64 = 1_700_000_000;

    /// Distinguishes test directories created by one test process.
    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A fresh directory under the system temp dir, removed on drop.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("yoink-net-test-{}-{n}-{label}", std::process::id()));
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

    fn store_at(paths: &AppPaths) -> IdentityStore {
        IdentityStore::new(
            paths.clone(),
            Arc::new(MemSecretStore),
            Arc::new(FakeClock::new(NOW)),
        )
    }

    fn sha256_of(bytes: &[u8]) -> [u8; 32] {
        ring::digest::digest(&ring::digest::SHA256, bytes)
            .as_ref()
            .try_into()
            .unwrap()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// A complete identity file holding `record`, as the store writes it.
    fn file_bytes_for(record: &IdentityRecordV1) -> Vec<u8> {
        let plaintext = postcard::to_allocvec(record).unwrap();
        envelope(&plaintext)
    }

    /// Magic, version and the protected `plaintext`.
    fn envelope(plaintext: &[u8]) -> Vec<u8> {
        let mut bytes = b"YNKI".to_vec();
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&MemSecretStore.protect(plaintext).unwrap());
        bytes
    }

    #[test]
    fn generates_on_first_run_and_survives_restart() {
        let dir = TestDir::new("restart");
        let paths = dir.app_paths();
        let path = paths.identity_bin();
        assert!(!path.exists());

        let first = store_at(&paths).load_or_create().unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"YNKI");
        assert_eq!(&bytes[4..6], &1u16.to_le_bytes());
        // The private key is never stored in the clear.
        let key = first.key_pkcs8_der();
        assert!(!key.is_empty());
        assert!(!bytes.windows(key.len()).any(|w| w == key));
        assert_eq!(entries(&paths.config_dir), ["identity.bin"]);

        // A second store, as after a restart, loads the same identity.
        let second = store_at(&paths).load_or_create().unwrap();
        assert_eq!(second.device_id(), first.device_id());
        assert_eq!(second.cert_fingerprint(), first.cert_fingerprint());
        assert_eq!(second.cert_der(), first.cert_der());
        assert_eq!(second.key_pkcs8_der(), first.key_pkcs8_der());
        assert_eq!(second.created_unix_secs(), NOW);
        // Loading does not rewrite the file.
        assert_eq!(fs::read(&path).unwrap(), bytes);

        // DeviceId is the SHA-256 of the SPKI, CertFingerprint of the cert.
        let key_pair = rcgen::KeyPair::try_from(first.key_pkcs8_der()).unwrap();
        assert_eq!(key_pair.algorithm(), &rcgen::PKCS_ECDSA_P256_SHA256);
        let spki = key_pair.subject_public_key_info();
        assert_eq!(first.device_id(), DeviceId(sha256_of(&spki)));
        assert_eq!(
            first.cert_fingerprint(),
            CertFingerprint(sha256_of(first.cert_der()))
        );

        // A fresh identity elsewhere is a different device.
        let other_dir = TestDir::new("restart-other");
        let other = store_at(&other_dir.app_paths()).load_or_create().unwrap();
        assert_ne!(other.device_id(), first.device_id());
        assert_ne!(other.cert_fingerprint(), first.cert_fingerprint());
    }

    #[test]
    fn corrupted_file_errors_without_overwriting_until_user_confirms_reset() {
        let dir = TestDir::new("reset");
        let paths = dir.app_paths();
        let path = paths.identity_bin();
        let store = store_at(&paths);

        // With no file, a reset quarantines nothing.
        let (initial, moved) = store.confirm_reset_corrupted().unwrap();
        assert_eq!(moved, None);
        assert_eq!(
            store.load_or_create().unwrap().device_id(),
            initial.device_id()
        );

        // Damage the stored ciphertext.
        let mut damaged = fs::read(&path).unwrap();
        let last = damaged.len() - 1;
        damaged[last] ^= 0x01;
        fs::write(&path, &damaged).unwrap();

        for _ in 0..2 {
            match store.load_or_create() {
                Err(IdentityError::Corrupted { path: reported }) => assert_eq!(reported, path),
                other => panic!("expected Corrupted, got {other:?}"),
            }
            assert_eq!(fs::read(&path).unwrap(), damaged);
            assert_eq!(entries(&paths.config_dir), ["identity.bin"]);
        }

        let (fresh, moved) = store.confirm_reset_corrupted().unwrap();
        let moved = moved.unwrap();
        assert_eq!(
            moved,
            paths.config_dir.join(format!("identity.bin.corrupt.{NOW}"))
        );
        assert_eq!(fs::read(&moved).unwrap(), damaged);
        assert_ne!(fresh.device_id(), initial.device_id());
        assert_ne!(fresh.cert_fingerprint(), initial.cert_fingerprint());

        let reloaded = store_at(&paths).load_or_create().unwrap();
        assert_eq!(reloaded.device_id(), fresh.device_id());
        assert_eq!(reloaded.cert_der(), fresh.cert_der());
        assert_eq!(
            entries(&paths.config_dir),
            [
                "identity.bin".to_string(),
                format!("identity.bin.corrupt.{NOW}")
            ]
        );
    }

    #[test]
    fn wrong_magic_or_tampered_ciphertext_surfaces_corrupted_error() {
        let clock = FakeClock::new(NOW);
        let a = DeviceIdentity::generate(&clock).unwrap();
        let b = DeviceIdentity::generate(&clock).unwrap();
        let record_of = |cert: &DeviceIdentity, key: &DeviceIdentity| IdentityRecordV1 {
            cert_der: cert.cert_der().to_vec(),
            key_pkcs8_der: key.key_pkcs8_der().to_vec(),
            created_unix_secs: NOW,
        };
        let valid = file_bytes_for(&record_of(&a, &a));

        let mut wrong_magic = valid.clone();
        wrong_magic[0] = b'X';
        let mut wrong_version = valid.clone();
        wrong_version[4..6].copy_from_slice(&2u16.to_le_bytes());
        let mut flipped = valid.clone();
        let middle = valid.len() / 2;
        flipped[middle] ^= 0x01;
        let mut trailing = postcard::to_allocvec(&record_of(&a, &a)).unwrap();
        trailing.push(0);
        let bad_key = IdentityRecordV1 {
            cert_der: a.cert_der().to_vec(),
            key_pkcs8_der: vec![0x30, 0x03, 0x02, 0x01, 0x00],
            created_unix_secs: NOW,
        };
        let p384 = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        let p384_cert = rcgen::CertificateParams::new(vec!["yoink.local".to_string()])
            .unwrap()
            .self_signed(&p384)
            .unwrap();
        let wrong_algorithm = IdentityRecordV1 {
            cert_der: p384_cert.der().to_vec(),
            key_pkcs8_der: p384.serialize_der(),
            created_unix_secs: NOW,
        };

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("wrong magic", wrong_magic),
            ("wrong version", wrong_version),
            ("truncated", valid[..valid.len() - 1].to_vec()),
            ("header only", valid[..6].to_vec()),
            ("short header", valid[..3].to_vec()),
            ("flipped ciphertext byte", flipped),
            ("empty", Vec::new()),
            ("oversized", vec![0u8; 64 * 1024 + 1]),
            ("trailing postcard bytes", envelope(&trailing)),
            ("garbage plaintext", envelope(b"not a record")),
            ("unparsable key", file_bytes_for(&bad_key)),
            (
                "cert from another identity",
                file_bytes_for(&record_of(&b, &a)),
            ),
            (
                "key from another identity",
                file_bytes_for(&record_of(&a, &b)),
            ),
            ("not a P-256 key", file_bytes_for(&wrong_algorithm)),
        ];
        // The valid file itself loads, so each case fails for its own reason.
        let dir = TestDir::new("valid");
        let paths = dir.app_paths();
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(paths.identity_bin(), &valid).unwrap();
        let loaded = store_at(&paths).load_or_create().unwrap();
        assert_eq!(loaded.device_id(), a.device_id());
        assert_eq!(loaded.cert_fingerprint(), a.cert_fingerprint());

        for (label, bytes) in cases {
            let dir = TestDir::new("tampered");
            let paths = dir.app_paths();
            let path = paths.identity_bin();
            fs::create_dir_all(&paths.config_dir).unwrap();
            fs::write(&path, &bytes).unwrap();
            let store = store_at(&paths);
            match store.load_or_create() {
                Err(IdentityError::Corrupted { path: reported }) => {
                    assert_eq!(reported, path, "{label}");
                }
                other => panic!("{label}: expected Corrupted, got {other:?}"),
            }
            assert_eq!(fs::read(&path).unwrap(), bytes, "{label}: file changed");
            assert_eq!(entries(&paths.config_dir), ["identity.bin"], "{label}");
        }

        // An identity path that cannot be read is an I/O error, not corruption.
        let dir = TestDir::new("is-dir");
        let paths = dir.app_paths();
        fs::create_dir_all(paths.identity_bin()).unwrap();
        match store_at(&paths).load_or_create() {
            Err(IdentityError::Persistence(PersistenceError::Io { .. })) => {}
            other => panic!("expected Persistence(Io), got {other:?}"),
        }
        assert!(paths.identity_bin().is_dir());
    }

    #[test]
    fn debug_output_of_device_identity_redacts_private_key() {
        let clock = FakeClock::new(NOW);
        let identity = DeviceIdentity::generate(&clock).unwrap();
        let key = identity.key_pkcs8_der().to_vec();
        let key_hex = hex(&key);

        let debug = format!("{identity:?}");
        assert!(debug.contains("redacted"), "{debug}");
        assert!(debug.contains(&identity.device_id().short_hex()), "{debug}");
        assert!(!debug.contains(&format!("{key:?}")), "{debug}");
        assert!(!debug.contains(&key_hex), "{debug}");
        let alternate = format!("{identity:#?}");
        assert!(alternate.contains("redacted"));
        for window in key.windows(8) {
            let window_hex = hex(window);
            let window_dec = format!("{window:?}");
            let window_dec = window_dec.trim_start_matches('[').trim_end_matches(']');
            for rendered in [&debug, &alternate] {
                assert!(!rendered.contains(&window_hex));
                assert!(!rendered.contains(window_dec));
            }
        }

        // The stored record redacts the key too.
        let record = IdentityRecordV1 {
            cert_der: identity.cert_der().to_vec(),
            key_pkcs8_der: key.clone(),
            created_unix_secs: NOW,
        };
        let record_debug = format!("{record:?}");
        assert!(record_debug.contains("redacted"));
        assert!(!record_debug.contains(&format!("{key:?}")));
        assert!(!record_debug.contains(&key_hex));

        // Error messages name paths and reasons only.
        let errors = [
            IdentityError::Corrupted {
                path: PathBuf::from("C:/cfg/identity.bin"),
            },
            IdentityError::CertGen(rcgen::Error::CouldNotParseKeyPair.to_string()),
            IdentityError::Secret(yoink_platform::SecretStoreError::Unprotect(
                "checksum mismatch".to_string(),
            )),
        ];
        for error in &errors {
            for rendered in [error.to_string(), format!("{error:?}")] {
                assert!(!rendered.contains(&key_hex), "{rendered}");
                assert!(!rendered.contains(&format!("{key:?}")), "{rendered}");
            }
        }

        // Wiping zeroes the key bytes in place (what Drop does).
        let mut wiped = DeviceIdentity::generate(&clock).unwrap();
        assert!(wiped.key_pkcs8_der().iter().any(|&b| b != 0));
        wiped.wipe_key();
        assert!(wiped.key_pkcs8_der().iter().all(|&b| b == 0));
    }

    #[test]
    fn default_device_name_sanitizes_controls_and_keeps_underscores() {
        assert_eq!(
            device_name_from(Some("OJAS_PREDATOR"), None),
            "OJAS_PREDATOR"
        );
        assert_eq!(
            device_name_from(Some("OJAS_PREDATOR"), Some("other")),
            "OJAS_PREDATOR"
        );
        assert_eq!(device_name_from(Some("\u{202E}PC\n"), None), "PC");
        assert_eq!(device_name_from(Some(""), Some("laptop")), "laptop");
        assert_eq!(device_name_from(Some(" \t\r\n"), Some("laptop")), "laptop");
        assert_eq!(device_name_from(None, Some("my_host")), "my_host");
        assert_eq!(
            device_name_from(Some("\u{202E}\u{FEFF}"), Some("\t")),
            "Yoink device"
        );
        assert_eq!(device_name_from(Some(""), None), "Yoink device");
        assert_eq!(device_name_from(None, None), DEFAULT_DEVICE_NAME);
        let long = "a".repeat(200);
        assert_eq!(device_name_from(Some(&long), None), "a".repeat(64));

        let name = default_device_name();
        assert!(!name.is_empty());
        assert!(name.chars().count() <= MAX_NAME_CHARS);
        assert_eq!(sanitize_name(&name, MAX_NAME_CHARS), name);
    }
}
