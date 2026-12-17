//! rustls/quinn wiring for the two ALPN protocols in spec 3.6.
//!
//! The pattern used here (verified against quinn 0.11.12's own
//! `insecure_connection.rs` example and the rustls 0.23 `danger` traits):
//!
//! - `rustls::ClientConfig::builder_with_provider(...) -> with_protocol_versions
//!   -> dangerous() -> with_custom_certificate_verifier(verifier)
//!   -> with_client_auth_cert(certs, key)`, then
//!   `quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(crypto)?))`.
//! - `rustls::ServerConfig::builder_with_provider(...) -> with_protocol_versions
//!   -> with_client_cert_verifier(verifier) -> with_single_cert(certs, key)`,
//!   then `quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from
//!   (crypto)?))`.
//! - TLS is pinned to 1.3 only; QUIC cannot negotiate anything else anyway.
//! - ALPN is a plain `Vec<Vec<u8>>` set on the rustls config before wrapping.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};

use crate::Alpn;
use crate::cert::{Fingerprint, Identity};

/// Build a quinn `ServerConfig` for one ALPN protocol.
///
/// `pinned` is the set of acceptable client certificate fingerprints; it is
/// only consulted when `alpn == Alpn::Yoink`. In pair mode every client cert
/// is accepted (and its fingerprint can be read afterwards via
/// [`peer_fingerprint`]).
pub fn server_config(
    alpn: Alpn,
    id: &Identity,
    pinned: &HashSet<[u8; 32]>,
) -> Result<quinn::ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier: Arc<dyn ClientCertVerifier> = match alpn {
        Alpn::Pair => Arc::new(AcceptAnyPeer::new(provider.clone())),
        Alpn::Yoink => Arc::new(PinnedPeer::new(provider.clone(), pinned.clone())),
    };
    let mut crypto = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![id.cert_der.clone()], id.key.clone_key())?;
    crypto.alpn_protocols = vec![alpn.wire().to_vec()];

    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(crypto)?));
    cfg.transport_config(transport());
    Ok(cfg)
}

/// Build a quinn `ClientConfig` for one ALPN protocol.
///
/// `pinned` is the set of acceptable *server* certificate fingerprints; only
/// consulted for `Alpn::Yoink`. Pair mode accepts any server cert.
pub fn client_config(
    alpn: Alpn,
    id: &Identity,
    pinned: &HashSet<[u8; 32]>,
) -> Result<quinn::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier: Arc<dyn ServerCertVerifier> = match alpn {
        Alpn::Pair => Arc::new(AcceptAnyPeer::new(provider.clone())),
        Alpn::Yoink => Arc::new(PinnedPeer::new(provider.clone(), pinned.clone())),
    };
    let mut crypto = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![id.cert_der.clone()], id.key.clone_key())?;
    crypto.alpn_protocols = vec![alpn.wire().to_vec()];

    let mut cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(crypto)?));
    cfg.transport_config(transport());
    Ok(cfg)
}

/// Transport settings shared by both ends: datagrams enabled (both
/// directions), 1 s keep-alive, 15 s idle timeout.
fn transport() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.datagram_receive_buffer_size(Some(1 << 20));
    t.datagram_send_buffer_size(1 << 20);
    t.keep_alive_interval(Some(Duration::from_secs(1)));
    t.max_idle_timeout(Some(quinn::VarInt::from_u32(15_000).into()));
    Arc::new(t)
}

/// Fingerprint of the peer's end-entity certificate on an established
/// connection. This is how pair mode "records" the fingerprint: the verifier
/// accepts the cert during the handshake, and afterwards the chain is pulled
/// out of `peer_identity()` (a `Vec<CertificateDer>` under the rustls crypto).
pub fn peer_fingerprint(conn: &quinn::Connection) -> Option<Fingerprint> {
    let identity = conn.peer_identity()?;
    let chain = identity.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    chain.first().map(|c| Fingerprint::of_der(c.as_ref()))
}

/// Pair-mode verifier: accepts any certificate presented by the peer.
/// Implements both `ServerCertVerifier` (client side checking the server)
/// and `ClientCertVerifier` (server side checking the client).
#[derive(Debug)]
struct AcceptAnyPeer {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl AcceptAnyPeer {
    fn new(provider: Arc<rustls::crypto::CryptoProvider>) -> Self {
        Self { provider }
    }
}

/// `yoink/1` verifier: accepts a peer certificate only when its SHA-256
/// fingerprint is in the pinned set. Implements both verifier traits.
#[derive(Debug)]
struct PinnedPeer {
    provider: Arc<rustls::crypto::CryptoProvider>,
    pinned: HashSet<[u8; 32]>,
}

impl PinnedPeer {
    fn new(provider: Arc<rustls::crypto::CryptoProvider>, pinned: HashSet<[u8; 32]>) -> Self {
        Self { provider, pinned }
    }
}

/// Verify the CertificateVerify signature the same way rustls' own webpki
/// verifiers do. QUIC is TLS 1.3 only, but the traits require both.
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

impl ServerCertVerifier for AcceptAnyPeer {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    impl_sig_checks!();
}

impl ClientCertVerifier for AcceptAnyPeer {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        // Empty hints: per RFC 8446 the client should offer whatever cert it
        // has. Our clients always present one.
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    impl_sig_checks!();
}

impl ServerCertVerifier for PinnedPeer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp = Fingerprint::of_der(end_entity.as_ref());
        if self.pinned.contains(&fp.0) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "server certificate fingerprint {} is not pinned",
                fp.to_hex()
            )))
        }
    }

    impl_sig_checks!();
}

impl ClientCertVerifier for PinnedPeer {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let fp = Fingerprint::of_der(end_entity.as_ref());
        if self.pinned.contains(&fp.0) {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "client certificate fingerprint {} is not pinned",
                fp.to_hex()
            )))
        }
    }

    impl_sig_checks!();
}
