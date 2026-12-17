//! Self-signed certificate identities for the spike.
//!
//! A `Fingerprint` is the SHA-256 of the certificate's DER encoding — the same
//! thing the verifiers in [`crate::tls`] pin on. Identities can optionally be
//! persisted as raw `cert.der` + `key.der` files so two invocations of the
//! binary can pin each other's fingerprints (DER is byte-stable; re-encoding
//! PEM through rcgen is not guaranteed to round-trip).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};

/// A generated device identity: a self-signed cert plus its private key.
///
/// Never log the key material; only the DER certificate may be printed.
pub struct Identity {
    pub cert_der: CertificateDer<'static>,
    pub key: PrivateKeyDer<'static>,
}

impl Identity {
    /// SHA-256 fingerprint of the certificate DER.
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of_der(self.cert_der.as_ref())
    }
}

/// Generate a fresh self-signed certificate for `localhost`.
pub fn generate() -> Result<Identity> {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .context("rcgen self-signed cert generation failed")?;
    Ok(Identity {
        cert_der: cert.der().clone(),
        key: PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
    })
}

/// Load an identity previously stored by [`store`], or generate and store a
/// new one if `dir` does not contain `cert.der`/`key.der`.
pub fn load_or_generate(dir: &Path) -> Result<Identity> {
    let cert_path = dir.join("cert.der");
    let key_path = dir.join("key.der");
    if cert_path.exists() && key_path.exists() {
        let cert = std::fs::read(&cert_path).context("reading cert.der")?;
        let key = std::fs::read(&key_path).context("reading key.der")?;
        return Ok(Identity {
            cert_der: CertificateDer::from(cert),
            key: PrivatePkcs8KeyDer::from(key).into(),
        });
    }
    let id = generate()?;
    std::fs::create_dir_all(dir).context("creating identity dir")?;
    std::fs::write(&cert_path, id.cert_der.as_ref()).context("writing cert.der")?;
    let PrivateKeyDer::Pkcs8(pkcs8) = &id.key else {
        anyhow::bail!("generated key is not PKCS#8");
    };
    std::fs::write(&key_path, pkcs8.secret_pkcs8_der()).context("writing key.der")?;
    Ok(id)
}

/// Where an identity lives on disk (for `--identity <dir>` flags).
pub fn default_identity_dir() -> PathBuf {
    PathBuf::from("s4-identity")
}

/// SHA-256 of a certificate's DER bytes, used for pinning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub [u8; 32]);

impl Fingerprint {
    /// Hash DER-encoded certificate bytes.
    pub fn of_der(der: &[u8]) -> Self {
        Self(Sha256::digest(der).into())
    }

    /// Parse a 64-character lowercase/uppercase hex fingerprint.
    pub fn from_hex(s: &str) -> Result<Self> {
        let bytes = hex::decode(s.trim()).context("fingerprint must be hex")?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("fingerprint must be 32 bytes (64 hex chars)"))?;
        Ok(Self(arr))
    }

    /// Lowercase hex string, safe to log (public key material only).
    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }

    /// First 8 hex chars, matching the spec's "fingerprint prefix" in TXT.
    pub fn prefix_hex(self) -> String {
        self.to_hex()[..8].to_string()
    }
}
