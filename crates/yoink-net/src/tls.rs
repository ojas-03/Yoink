//! rustls configuration for the transport (spec 3.6): TLS 1.3 only, an
//! explicit *ring* provider, mutual authentication with self-signed device
//! certificates, and certificate verifiers that check signatures and
//! fingerprints instead of WebPKI chains.
//!
//! Ported from the S4 spike (`spikes/s4-net/src/tls.rs`), proven between
//! two real PCs with quinn 0.11.12 and rustls 0.23:
//!
//! - Client: `ClientConfig::builder_with_provider(ring) ->
//!   with_protocol_versions(&[&TLS13]) -> dangerous() ->
//!   with_custom_certificate_verifier(..) -> with_client_cert_resolver(..)`.
//! - Server: `ServerConfig::builder_with_provider(ring) ->
//!   with_protocol_versions(&[&TLS13]) -> with_client_cert_verifier(..) ->
//!   with_cert_resolver(..)`.
//!
//! Every verifier checks the TLS 1.3 `CertificateVerify` signature through
//! the provider's `signature_verification_algorithms`, so a peer must hold
//! the private key of the certificate it presents. Which certificates are
//! acceptable is decided by fingerprint:
//!
//! - [`AcceptAnySignedPeer`] accepts any certificate (pairing, and every
//!   incoming client: the endpoint enforces pins after the handshake,
//!   once it knows the negotiated ALPN), optionally only one expected
//!   fingerprint.
//! - [`PinnedServerVerifier`] accepts a server only if its fingerprint is
//!   in the shared [`PinSet`].
//!
//! Session resumption is disabled on both sides: a resumed TLS 1.3 session
//! skips certificate verification, which would bypass the pin check.

use std::fmt;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};
use yoink_proto::{CertFingerprint, DeviceId};

use crate::endpoint::{ALPN_PAIR, ALPN_YOINK, Alpn, PinSet, TransportError};
use crate::identity::DeviceIdentity;

/// The SHA-256 fingerprint of a DER certificate: the value pinned in the
/// trust store (spec 3.6).
pub fn cert_fingerprint_of(der: &[u8]) -> CertFingerprint {
    CertFingerprint(sha256(der))
}

/// The [`DeviceId`] of the key in a DER certificate: the SHA-256 of its
/// SubjectPublicKeyInfo. Fails if the bytes are not a parsable
/// certificate; the error never contains the bytes.
pub fn device_id_of_cert(der: &[u8]) -> Result<DeviceId, TransportError> {
    let cert = CertificateDer::from(der);
    let parsed = ParsedCertificate::try_from(&cert)
        .map_err(|_| TransportError::Tls("peer certificate does not parse".to_owned()))?;
    let spki = parsed.subject_public_key_info();
    Ok(DeviceId(sha256(spki.as_ref())))
}

/// The *ring* crypto provider, built explicitly for every config rather
/// than installed as a process-wide default.
///
/// rustls 0.23.48 deprecates `ring::default_provider` because *ring* has no
/// post-quantum key exchange. The workspace uses *ring* on purpose
/// (`aws-lc-rs` is excluded, see the workspace `Cargo.toml`), and the
/// pieces needed to build the provider by hand are not public, so the
/// deprecation is allowed here, in this one place.
#[allow(deprecated)]
fn ring_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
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

/// This device's certificate and loaded signing key, plus the crypto
/// provider every config is built with. The PKCS#8 bytes are handed to
/// the provider once and not kept here (invariant I6).
pub(crate) struct LocalCert {
    /// The explicit *ring* provider; never a process-wide default.
    provider: Arc<CryptoProvider>,
    /// Presents our certificate as server and as client.
    certified: Arc<SingleCertAndKey>,
}

impl fmt::Debug for LocalCert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalCert").finish_non_exhaustive()
    }
}

impl LocalCert {
    /// Loads the identity's key with the *ring* provider and checks that
    /// it matches the certificate.
    pub(crate) fn from_identity(identity: &DeviceIdentity) -> Result<Self, TransportError> {
        let provider = Arc::new(ring_provider());
        let cert = CertificateDer::from(identity.cert_der().to_vec());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_pkcs8_der().to_vec()));
        let certified = CertifiedKey::from_der(vec![cert], key, &provider)
            .map_err(|_| TransportError::Tls("device key or certificate rejected".to_owned()))?;
        Ok(Self {
            provider,
            certified: Arc::new(SingleCertAndKey::from(certified)),
        })
    }
}

/// Maps a rustls configuration error to a [`TransportError::Tls`]. These
/// errors come from local configuration, never from peer bytes.
fn config_error(e: rustls::Error) -> TransportError {
    TransportError::Tls(e.to_string())
}

/// The server side for every incoming connection: offers both ALPN
/// protocols, requires a client certificate and checks its signature. The
/// endpoint enforces pins after the handshake, once the ALPN is known.
pub(crate) fn server_crypto(local: &LocalCert) -> Result<rustls::ServerConfig, TransportError> {
    let verifier = Arc::new(AcceptAnySignedPeer::new(local.provider.clone(), None));
    let mut crypto = rustls::ServerConfig::builder_with_provider(local.provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(config_error)?
        .with_client_cert_verifier(verifier)
        .with_cert_resolver(local.certified.clone());
    crypto.alpn_protocols = vec![ALPN_YOINK.to_vec(), ALPN_PAIR.to_vec()];
    crypto.send_tls13_tickets = 0;
    crypto.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    Ok(crypto)
}

/// The client side of one outgoing connection, offering only `alpn` and
/// presenting our certificate.
///
/// - [`Alpn::Pair`]: any server whose signature checks out, or only
///   `expected` when it is `Some`.
/// - [`Alpn::Yoink`]: only a server whose fingerprint is in `pins` (read at
///   handshake time) and equals `expected` when it is `Some`.
pub(crate) fn client_crypto(
    local: &LocalCert,
    alpn: Alpn,
    pins: &PinSet,
    expected: Option<CertFingerprint>,
) -> Result<rustls::ClientConfig, TransportError> {
    let provider = local.provider.clone();
    let verifier: Arc<dyn ServerCertVerifier> = match alpn {
        Alpn::Pair => Arc::new(AcceptAnySignedPeer::new(provider.clone(), expected)),
        Alpn::Yoink => Arc::new(PinnedServerVerifier::new(
            provider.clone(),
            pins.clone(),
            expected,
        )),
    };
    let mut crypto = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(config_error)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_cert_resolver(local.certified.clone());
    crypto.alpn_protocols = vec![alpn.as_bytes().to_vec()];
    crypto.resumption = rustls::client::Resumption::disabled();
    Ok(crypto)
}

/// The error a verifier returns for a certificate it does not accept. It
/// makes rustls send a `bad_certificate` alert and abort the handshake.
fn refused() -> rustls::Error {
    rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)
}

/// Accepts any peer certificate whose `CertificateVerify` signature
/// checks out, or only the `expected` fingerprint when set. Used as the
/// client verifier on every incoming connection and as the server verifier
/// when dialing `yoink-pair/1`.
#[derive(Debug)]
pub(crate) struct AcceptAnySignedPeer {
    /// Verifies the handshake signatures.
    provider: Arc<CryptoProvider>,
    /// The only fingerprint accepted, when the caller knows it.
    expected: Option<CertFingerprint>,
}

impl AcceptAnySignedPeer {
    /// A verifier accepting any signed certificate, or only `expected`.
    pub(crate) fn new(provider: Arc<CryptoProvider>, expected: Option<CertFingerprint>) -> Self {
        Self { provider, expected }
    }

    /// Whether `end_entity` is acceptable.
    fn check(&self, end_entity: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        match self.expected {
            Some(fp) if fp != cert_fingerprint_of(end_entity.as_ref()) => Err(refused()),
            _ => Ok(()),
        }
    }
}

/// Accepts a server certificate only when its fingerprint is in the shared
/// [`PinSet`] at handshake time, and equals `expected` when set. Used when
/// dialing `yoink/1`.
#[derive(Debug)]
pub(crate) struct PinnedServerVerifier {
    /// Verifies the handshake signatures.
    provider: Arc<CryptoProvider>,
    /// Shared with the endpoint; the engine replaces pins at runtime.
    pins: PinSet,
    /// The only fingerprint accepted, when the caller knows it.
    expected: Option<CertFingerprint>,
}

impl PinnedServerVerifier {
    /// A verifier accepting only pinned servers, or only `expected`.
    pub(crate) fn new(
        provider: Arc<CryptoProvider>,
        pins: PinSet,
        expected: Option<CertFingerprint>,
    ) -> Self {
        Self {
            provider,
            pins,
            expected,
        }
    }
}

/// The signature checks rustls' own WebPKI verifiers make. QUIC is TLS 1.3
/// only, but the traits require the TLS 1.2 method too.
macro_rules! impl_sig_checks {
    () => {
        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(
                message,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            )
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(
                message,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.provider
                .signature_verification_algorithms
                .supported_schemes()
        }
    };
}

impl ServerCertVerifier for AcceptAnySignedPeer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.check(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    impl_sig_checks!();
}

impl ClientCertVerifier for AcceptAnySignedPeer {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        // Empty hints: per RFC 8446 the client offers whatever certificate
        // it has. Yoink clients always present one.
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.check(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    impl_sig_checks!();
}

impl ServerCertVerifier for PinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp = cert_fingerprint_of(end_entity.as_ref());
        let expected_ok = self.expected.is_none_or(|e| e == fp);
        if expected_ok && self.pins.contains(&fp) {
            Ok(ServerCertVerified::assertion())
        } else {
            tracing::debug!(peer = %fp.prefix_hex(), "refusing unpinned server certificate");
            Err(refused())
        }
    }

    impl_sig_checks!();
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use yoink_testkit::FakeClock;

    use super::*;
    use crate::identity::DeviceIdentity;

    #[test]
    fn device_id_of_cert_matches_identity_device_id() {
        let identity = DeviceIdentity::generate(&FakeClock::new(1_700_000_000)).unwrap();
        assert_eq!(
            device_id_of_cert(identity.cert_der()).unwrap(),
            identity.device_id()
        );
        assert_eq!(
            cert_fingerprint_of(identity.cert_der()),
            identity.cert_fingerprint()
        );
        // Bytes that are not a certificate are an error, not a panic.
        assert!(device_id_of_cert(b"not a certificate").is_err());
        assert!(device_id_of_cert(&[]).is_err());
    }
}
