//! The QUIC transport endpoint (spec 3.6).
//!
//! One [`TransportEndpoint`] owns one UDP socket and both accepts and dials,
//! so mDNS adverts and join-by-address need a single port for pairing and
//! room traffic. Two ALPN protocols share it:
//!
//! - `yoink-pair/1` ([`Alpn::Pair`]): any self-signed peer whose TLS
//!   signature checks out; the peer's fingerprint is recorded for pairing.
//! - `yoink/1` ([`Alpn::Yoink`]): only peers whose certificate fingerprint
//!   is in the shared [`PinSet`]. Outgoing, the TLS verifier aborts the
//!   handshake. Incoming, [`TransportEndpoint::accept`] closes the
//!   connection right after the handshake, before any stream or datagram
//!   is handed out, because the ALPN is only known then.
//!
//! The first message on every channel is a [`Hello`] in each direction.
//! The `Hello` must name the device and certificate the TLS handshake
//! proved (invariant I8) and have the same major version; otherwise a
//! `HelloReject` is sent and the connection closed.
//!
//! Frames are bounded: the 4-byte length header is checked against the
//! protocol limit before the body is allocated or read (invariant I8).

use std::collections::HashSet;
use std::fmt;
use std::marker::PhantomData;
use std::net::SocketAddr;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use quinn::crypto::rustls::{HandshakeData, QuicClientConfig, QuicServerConfig};
use quinn::{ReadExactError, VarInt};
use rustls::pki_types::CertificateDer;
use yoink_proto::{
    Capabilities, CertFingerprint, ClipboardMessage, CodecError, ControlMessage, DeviceId, Hello,
    InputMessage, PairMessage, ProtocolVersion, TransferMessage, WindowMessage, WireErrorCode,
    check_frame_len_within, decode_clipboard_payload, decode_control_payload, decode_input_payload,
    decode_pair_payload, decode_transfer_payload, decode_window_payload, encode_clipboard,
    encode_control, encode_input, encode_pair, encode_transfer, encode_window,
};

use crate::congestion::ShortQueueConfig;
use crate::identity::DeviceIdentity;
use crate::tls::{self, LocalCert, cert_fingerprint_of, device_id_of_cert};

/// ALPN of the pairing protocol (spec 3.6).
pub const ALPN_PAIR: &[u8] = b"yoink-pair/1";

/// ALPN of the room and control protocol (spec 3.6).
pub const ALPN_YOINK: &[u8] = b"yoink/1";

/// QUIC keep-alive interval: frequent enough that a lost peer is noticed
/// within [`IDLE_TIMEOUT`] (spec 3.6 liveness).
pub const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(1);

/// A connection with no packets for this long is dead (spec 3.6
/// liveness): five missed keep-alives.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest datagram payload sent or accepted. Fits in one packet at
/// QUIC's minimum 1200-byte path MTU after packet and frame headers, so a
/// datagram never depends on path MTU discovery.
pub const MAX_DATAGRAM_BYTES: usize = 1024;

/// Received datagrams buffered before the oldest are dropped. Setting it
/// at all enables datagrams (without it `read_datagram` never fires,
/// ADR 0004); 64 KiB holds 64 full datagrams, plenty for real-time input
/// where stale events are worthless.
const DATAGRAM_RECEIVE_BUFFER_BYTES: usize = 64 * 1024;

/// Outgoing datagrams buffered under congestion before the oldest are
/// dropped; the same reasoning as the receive buffer.
const DATAGRAM_SEND_BUFFER_BYTES: usize = 64 * 1024;

/// Bidirectional streams a peer may have open at once: the control or
/// pairing channel, a few short-lived extras, some file copies and a
/// dozen windows, small so a peer cannot make us track many streams.
const MAX_CONCURRENT_BIDI_STREAMS: u32 = 32;

/// No channel uses unidirectional streams yet; later phases raise this.
const MAX_CONCURRENT_UNI_STREAMS: u32 = 0;

/// How long a `HelloReject` gets to reach the peer before the connection
/// is closed anyway. Closing discards unsent stream data, so the reject is
/// flushed first; a peer that never acknowledges cannot stall us longer.
const REJECT_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// TLS server name used when dialing. Peers pin certificates by
/// fingerprint and never check names; this matches the name in every
/// device certificate.
const SERVER_NAME: &str = "yoink.local";

/// Length of a frame header.
const FRAME_HEADER_LEN: usize = 4;

/// Connection close code: normal shutdown, or closing after the peer
/// refused our `Hello`.
pub const ERR_NORMAL: u32 = 0;

/// Connection close code: the peer broke the protocol (bad or missing
/// `Hello`, identity mismatch, unknown ALPN, oversized frame).
pub const ERR_PROTOCOL: u32 = 1;

/// Connection close code: the peer's major protocol version differs.
pub const ERR_VERSION: u32 = 2;

/// Connection close code: the peer's certificate is not pinned for
/// `yoink/1`.
pub const ERR_UNPINNED: u32 = 3;

/// Connection close code: a second connection to the same peer lost the
/// duplicate tie-break, or a newer session replaced this one.
pub const ERR_DUPLICATE: u32 = 4;

/// Stream reset code: the user cancelled what the stream was for.
pub const ERR_CANCELLED: u32 = 5;

/// The priority of pictures of windows. Everything else but files has 0 and
/// goes first.
const PICTURES_PRIORITY: i32 = -1;
/// The priority of file contents.
const FILES_PRIORITY: i32 = -2;

/// The two application protocols (spec 3.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alpn {
    /// `yoink-pair/1`: pairing with an unknown device.
    Pair,
    /// `yoink/1`: rooms and control between pinned devices.
    Yoink,
}

impl Alpn {
    /// The ALPN identifier on the wire.
    pub fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Pair => ALPN_PAIR,
            Self::Yoink => ALPN_YOINK,
        }
    }

    /// The protocol for a wire identifier, if it is one of ours.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        match bytes {
            ALPN_PAIR => Some(Self::Pair),
            ALPN_YOINK => Some(Self::Yoink),
            _ => None,
        }
    }
}

/// Why a transport operation failed. Messages never contain peer bytes or
/// key material.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// The UDP socket could not be bound, or no async runtime was running.
    #[error("bind/socket error: {0}")]
    Bind(#[from] std::io::Error),
    /// TLS could not be configured, or the peer's certificate is unusable.
    #[error("tls configuration error: {0}")]
    Tls(String),
    /// The QUIC connection failed or was closed. The text shows the close
    /// code but not the peer's reason bytes.
    #[error("quic connection error: {}", describe_connection_error(.0))]
    Connection(#[from] quinn::ConnectionError),
    /// The connection could not be started.
    #[error("quic connect error: {0}")]
    Connect(#[from] quinn::ConnectError),
    /// The peer's certificate is not pinned for `yoink/1`.
    #[error("unpinned peer certificate: {0:?}")]
    UnpinnedPeer(CertFingerprint),
    /// A channel was opened on a connection with the other ALPN.
    #[error("wrong ALPN for channel: got {got:?}, expected {expected:?}")]
    WrongAlpn {
        /// The connection's ALPN.
        got: Alpn,
        /// The ALPN the channel needs.
        expected: Alpn,
    },
    /// The handshake ended without one of our ALPN protocols.
    #[error("missing or unknown ALPN")]
    UnknownAlpn,
    /// A frame could not be encoded or decoded.
    #[error("protocol codec error: {0}")]
    Codec(#[from] CodecError),
    /// The `Hello` exchange was refused, by the peer (it sent a
    /// `HelloReject`) or by us (we sent one and closed the connection).
    #[error("peer rejected handshake: {0:?}")]
    Rejected(WireErrorCode),
    /// The channel needs a capability one `Hello` did not advertise —
    /// locally (checked before any stream is touched) or the peer's
    /// (refused at the `Hello`). The connection stays up.
    #[error("channel capability not negotiated: {0:?}")]
    MissingCapability(Capabilities),
    /// A message arrived where the protocol does not allow it.
    #[error("unexpected message during {0}")]
    UnexpectedMessage(&'static str),
    /// A stream failed or ended early.
    #[error("stream error: {0}")]
    Stream(String),
    /// The peer cancelled what the stream was for.
    #[error("cancelled by the peer")]
    Cancelled,
    /// A datagram could not be sent.
    #[error("datagram error: {0}")]
    Datagram(&'static str),
    /// A transport setting is out of range.
    #[error("transport configuration error: {0}")]
    Config(&'static str),
    /// A dial was asked to try an empty list of addresses.
    #[error("no candidate addresses to dial")]
    NoCandidates,
}

/// A connection error's text without the peer's free-form reason bytes.
fn describe_connection_error(e: &quinn::ConnectionError) -> String {
    match e {
        quinn::ConnectionError::ApplicationClosed(c) => {
            format!("closed by peer with code {}", c.error_code)
        }
        quinn::ConnectionError::ConnectionClosed(c) => {
            format!("aborted by peer with code {}", c.error_code)
        }
        // quinn's text for this variant appends the peer's reason phrase.
        quinn::ConnectionError::TransportError(t) => match t.frame {
            Some(frame) => format!("transport error {} in {frame}", t.code),
            None => format!("transport error {}", t.code),
        },
        other => other.to_string(),
    }
}

/// A read error as a [`TransportError`]. quinn's texts carry only codes.
fn read_error(e: quinn::ReadError) -> TransportError {
    match e {
        quinn::ReadError::ConnectionLost(c) => TransportError::Connection(c),
        quinn::ReadError::Reset(code) if code == VarInt::from_u32(ERR_CANCELLED) => {
            TransportError::Cancelled
        }
        other => TransportError::Stream(other.to_string()),
    }
}

/// A write error as a [`TransportError`]. quinn's texts carry only codes.
fn write_error(e: quinn::WriteError) -> TransportError {
    match e {
        quinn::WriteError::ConnectionLost(c) => TransportError::Connection(c),
        other => TransportError::Stream(other.to_string()),
    }
}

/// Kills a stream that carries a different channel's traffic so the
/// dialer's `open_*` fails loudly instead of the `Hello` exchange
/// cross-wiring two protocols (channels share an ALPN and identical
/// `Hello` encodings).
fn wrong_tag(mut send: quinn::SendStream, mut recv: quinn::RecvStream) -> TransportError {
    let _ = send.reset(VarInt::from_u32(ERR_PROTOCOL));
    let _ = recv.stop(VarInt::from_u32(ERR_PROTOCOL));
    TransportError::UnexpectedMessage("channel tag")
}

/// The certificate fingerprints accepted on `yoink/1`: paired devices and
/// the current room roster. Clones share one set, so the engine can
/// replace pins at runtime and new handshakes see the change.
#[derive(Clone, Default)]
pub struct PinSet(Arc<RwLock<HashSet<CertFingerprint>>>);

impl fmt::Debug for PinSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinSet").field("len", &self.len()).finish()
    }
}

impl PinSet {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces every pin with `fps`.
    pub fn replace_all(&self, fps: impl IntoIterator<Item = CertFingerprint>) {
        let new: HashSet<CertFingerprint> = fps.into_iter().collect();
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = new;
    }

    /// Adds one pin.
    pub fn insert(&self, fp: CertFingerprint) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(fp);
    }

    /// Removes one pin.
    pub fn remove(&self, fp: &CertFingerprint) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(fp);
    }

    /// Whether `fp` is pinned.
    pub fn contains(&self, fp: &CertFingerprint) -> bool {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(fp)
    }

    /// The number of pins.
    pub fn len(&self) -> usize {
        self.0.read().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Whether no fingerprint is pinned.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Transport settings shared by every connection, both directions.
fn transport_config() -> Result<Arc<quinn::TransportConfig>, TransportError> {
    let idle = quinn::IdleTimeout::try_from(IDLE_TIMEOUT)
        .map_err(|_| TransportError::Config("idle timeout out of range"))?;
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(KEEP_ALIVE_INTERVAL))
        .max_idle_timeout(Some(idle))
        .datagram_receive_buffer_size(Some(DATAGRAM_RECEIVE_BUFFER_BYTES))
        .datagram_send_buffer_size(DATAGRAM_SEND_BUFFER_BYTES)
        .congestion_controller_factory(Arc::new(ShortQueueConfig))
        .max_concurrent_bidi_streams(VarInt::from_u32(MAX_CONCURRENT_BIDI_STREAMS))
        .max_concurrent_uni_streams(VarInt::from_u32(MAX_CONCURRENT_UNI_STREAMS));
    Ok(Arc::new(t))
}

/// One QUIC endpoint on one UDP socket that accepts and dials both ALPN
/// protocols.
pub struct TransportEndpoint {
    /// The quinn endpoint.
    endpoint: quinn::Endpoint,
    /// Our certificate and signing key, for per-dial client configs.
    local: LocalCert,
    /// Shared with the verifiers and checked on every `yoink/1` accept.
    pins: PinSet,
    /// Shared transport settings.
    transport: Arc<quinn::TransportConfig>,
}

impl fmt::Debug for TransportEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportEndpoint")
            .field("local_addr", &self.endpoint.local_addr().ok())
            .field("pins", &self.pins)
            .finish_non_exhaustive()
    }
}

impl TransportEndpoint {
    /// Binds a UDP socket at `bind_addr` and starts accepting connections
    /// as `identity`. `pins` is shared: later changes apply to new
    /// handshakes. Must be called inside a tokio runtime.
    pub fn bind(
        bind_addr: SocketAddr,
        identity: &DeviceIdentity,
        pins: PinSet,
    ) -> Result<Self, TransportError> {
        let local = LocalCert::from_identity(identity)?;
        let transport = transport_config()?;
        let crypto = tls::server_crypto(&local)?;
        let quic = QuicServerConfig::try_from(crypto)
            .map_err(|_| TransportError::Tls("no QUIC initial cipher suite".to_owned()))?;
        let mut server = quinn::ServerConfig::with_crypto(Arc::new(quic));
        server.transport_config(transport.clone());
        let endpoint = quinn::Endpoint::server(server, bind_addr)?;
        Ok(Self {
            endpoint,
            local,
            pins,
            transport,
        })
    }

    /// The bound socket address.
    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.endpoint.local_addr()?)
    }

    /// Waits for the next incoming connection and completes its handshake.
    /// `None` once the endpoint is closed. A `yoink/1` peer whose
    /// certificate is not pinned is closed with [`ERR_UNPINNED`] and
    /// reported as [`TransportError::UnpinnedPeer`]; nothing of it is
    /// usable.
    pub async fn accept(&self) -> Option<Result<PeerConnection, TransportError>> {
        let incoming = self.endpoint.accept().await?;
        Some(self.complete_incoming(incoming).await)
    }

    /// Finishes the handshake of one incoming connection and checks it.
    async fn complete_incoming(
        &self,
        incoming: quinn::Incoming,
    ) -> Result<PeerConnection, TransportError> {
        let conn = incoming.await?;
        let peer = PeerConnection::from_established(conn)?;
        if peer.alpn == Alpn::Yoink && !self.pins.contains(&peer.peer_fp) {
            tracing::debug!(peer = %peer.peer_fp.prefix_hex(), "refusing unpinned client");
            peer.close(ERR_UNPINNED, b"unpinned");
            return Err(TransportError::UnpinnedPeer(peer.peer_fp));
        }
        tracing::debug!(
            peer = %peer.peer_fp.prefix_hex(),
            alpn = ?peer.alpn,
            "accepted connection"
        );
        Ok(peer)
    }

    /// Dials `addr` with `alpn`. For [`Alpn::Yoink`] the server must be in
    /// the [`PinSet`]; for [`Alpn::Pair`] any signed certificate is
    /// accepted. With `expected_fp`, the server must also have exactly that
    /// fingerprint.
    pub async fn dial(
        &self,
        addr: SocketAddr,
        alpn: Alpn,
        expected_fp: Option<CertFingerprint>,
    ) -> Result<PeerConnection, TransportError> {
        let crypto = tls::client_crypto(&self.local, alpn, &self.pins, expected_fp)?;
        let quic = QuicClientConfig::try_from(crypto)
            .map_err(|_| TransportError::Tls("no QUIC initial cipher suite".to_owned()))?;
        let mut config = quinn::ClientConfig::new(Arc::new(quic));
        config.transport_config(self.transport.clone());
        let conn = self
            .endpoint
            .connect_with(config, addr, SERVER_NAME)?
            .await?;
        let peer = PeerConnection::from_established(conn)?;
        // The verifier already enforced both; checked again so a change
        // there cannot silently weaken dialing.
        if peer.alpn != alpn {
            peer.close(ERR_PROTOCOL, b"wrong alpn");
            return Err(TransportError::WrongAlpn {
                got: peer.alpn,
                expected: alpn,
            });
        }
        if expected_fp.is_some_and(|fp| fp != peer.peer_fp) {
            peer.close(ERR_UNPINNED, b"unexpected certificate");
            return Err(TransportError::UnpinnedPeer(peer.peer_fp));
        }
        tracing::debug!(peer = %peer.peer_fp.prefix_hex(), ?alpn, "dialed connection");
        Ok(peer)
    }

    /// Closes every connection and stops accepting.
    pub fn close(&self) {
        self.endpoint
            .close(VarInt::from_u32(ERR_NORMAL), b"shutdown");
    }

    /// Waits until every connection has been closed and its close
    /// notification delivered, so the peer learns why.
    pub async fn wait_idle(&self) {
        self.endpoint.wait_idle().await;
    }
}

/// An established, authenticated QUIC connection.
#[derive(Clone)]
pub struct PeerConnection {
    /// SHA-256 of the peer's certificate, as proven by the handshake.
    pub peer_fp: CertFingerprint,
    /// SHA-256 of the public key in the peer's certificate.
    pub peer_device_id: DeviceId,
    /// The negotiated protocol.
    pub alpn: Alpn,
    /// The peer's address.
    pub remote_addr: SocketAddr,
    /// The quinn connection.
    conn: quinn::Connection,
}

impl fmt::Debug for PeerConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerConnection")
            .field("peer_fp", &self.peer_fp)
            .field("peer_device_id", &self.peer_device_id)
            .field("alpn", &self.alpn)
            .field("remote_addr", &self.remote_addr)
            .finish_non_exhaustive()
    }
}

/// What the first message on a channel turned out to be.
enum HelloStep {
    /// The peer's `Hello`.
    Hello(Hello),
    /// The peer refused our `Hello`.
    Reject(WireErrorCode),
    /// Anything else.
    Other,
}

/// The message type and codec of one channel kind.
trait ChannelKind {
    /// Messages on this channel.
    type Msg;
    /// The ALPN the channel belongs to.
    const ALPN: Alpn;
    /// First byte on the stream: the dialer writes it before the
    /// `Hello` frame and the acceptor checks it before reading one.
    /// ALPN is negotiated per connection, not per stream, and the
    /// `Hello`/`HelloReject` encodings are byte-identical across
    /// channels — without the tag an `accept_control` could consume an
    /// input stream (and vice versa) and complete a mismatched `Hello`.
    const TAG: u8;
    /// Capabilities both `Hello`s must advertise before the channel may
    /// be used (invariant I9: consent advertised, not assumed). The
    /// local `Hello` is checked before any stream is touched and the
    /// peer's right after its `Hello`; a missing bit refuses the
    /// channel without tearing down the connection.
    const REQUIRED_CAPS: Capabilities;
    /// Largest frame payload this channel accepts: checked at the
    /// header before the body is allocated or read (invariant I8).
    const MAX_FRAME_PAYLOAD: usize;
    /// One frame, header included.
    fn encode(msg: &Self::Msg) -> Result<Vec<u8>, CodecError>;
    /// One validated message from a payload.
    fn decode(payload: &[u8]) -> Result<Self::Msg, CodecError>;
    /// Wraps a `Hello`.
    fn hello(hello: Hello) -> Self::Msg;
    /// A `HelloReject`.
    fn reject(code: WireErrorCode, local_version: ProtocolVersion) -> Self::Msg;
    /// Classifies the first message.
    fn hello_step(msg: Self::Msg) -> HelloStep;
}

/// The control channel on `yoink/1`.
struct ControlKind;

impl ChannelKind for ControlKind {
    type Msg = ControlMessage;
    const ALPN: Alpn = Alpn::Yoink;
    const TAG: u8 = 1;
    const REQUIRED_CAPS: Capabilities = Capabilities(0);
    const MAX_FRAME_PAYLOAD: usize = yoink_proto::MAX_CONTROL_FRAME_BYTES;

    fn encode(msg: &ControlMessage) -> Result<Vec<u8>, CodecError> {
        encode_control(msg)
    }

    fn decode(payload: &[u8]) -> Result<ControlMessage, CodecError> {
        decode_control_payload(payload)
    }

    fn hello(hello: Hello) -> ControlMessage {
        ControlMessage::Hello(hello)
    }

    fn reject(code: WireErrorCode, local_version: ProtocolVersion) -> ControlMessage {
        ControlMessage::HelloReject {
            code,
            local_version,
        }
    }

    fn hello_step(msg: ControlMessage) -> HelloStep {
        match msg {
            ControlMessage::Hello(hello) => HelloStep::Hello(hello),
            ControlMessage::HelloReject { code, .. } => HelloStep::Reject(code),
            _ => HelloStep::Other,
        }
    }
}

/// The pairing channel on `yoink-pair/1`.
struct PairKind;

impl ChannelKind for PairKind {
    type Msg = PairMessage;
    const ALPN: Alpn = Alpn::Pair;
    const TAG: u8 = 2;
    const REQUIRED_CAPS: Capabilities = Capabilities(0);
    const MAX_FRAME_PAYLOAD: usize = yoink_proto::MAX_CONTROL_FRAME_BYTES;

    fn encode(msg: &PairMessage) -> Result<Vec<u8>, CodecError> {
        encode_pair(msg)
    }

    fn decode(payload: &[u8]) -> Result<PairMessage, CodecError> {
        decode_pair_payload(payload)
    }

    fn hello(hello: Hello) -> PairMessage {
        PairMessage::Hello(hello)
    }

    fn reject(code: WireErrorCode, local_version: ProtocolVersion) -> PairMessage {
        PairMessage::HelloReject {
            code,
            local_version,
        }
    }

    fn hello_step(msg: PairMessage) -> HelloStep {
        match msg {
            PairMessage::Hello(hello) => HelloStep::Hello(hello),
            PairMessage::HelloReject { code, .. } => HelloStep::Reject(code),
            _ => HelloStep::Other,
        }
    }
}

/// The input channel on `yoink/1` (phase-3 §1.1): a second bidirectional
/// stream carrying ordered input so it cannot head-of-line-block room
/// control; absolute cursor positions ride the datagram lane.
struct InputKind;

impl ChannelKind for InputKind {
    type Msg = InputMessage;
    const ALPN: Alpn = Alpn::Yoink;
    const TAG: u8 = 3;
    const REQUIRED_CAPS: Capabilities = Capabilities::INPUT;
    const MAX_FRAME_PAYLOAD: usize = yoink_proto::MAX_INPUT_FRAME_BYTES;

    fn encode(msg: &InputMessage) -> Result<Vec<u8>, CodecError> {
        encode_input(msg)
    }

    fn decode(payload: &[u8]) -> Result<InputMessage, CodecError> {
        decode_input_payload(payload)
    }

    fn hello(hello: Hello) -> InputMessage {
        InputMessage::Hello(hello)
    }

    fn reject(code: WireErrorCode, local_version: ProtocolVersion) -> InputMessage {
        InputMessage::HelloReject {
            code,
            local_version,
        }
    }

    fn hello_step(msg: InputMessage) -> HelloStep {
        match msg {
            InputMessage::Hello(hello) => HelloStep::Hello(hello),
            InputMessage::HelloReject { code, .. } => HelloStep::Reject(code),
            _ => HelloStep::Other,
        }
    }
}

/// The clipboard-fetch channel on `yoink/1` (phase-4 plan P4-T2): a
/// short-lived stream the offerer opens to answer one `ClipboardFetch`,
/// carrying a `Head`, then the payload frame or `Gone`.
struct ClipboardKind;

impl ChannelKind for ClipboardKind {
    type Msg = ClipboardMessage;
    const ALPN: Alpn = Alpn::Yoink;
    const TAG: u8 = 4;
    const REQUIRED_CAPS: Capabilities = Capabilities::CLIPBOARD;
    const MAX_FRAME_PAYLOAD: usize = yoink_proto::MAX_CLIPBOARD_FRAME_BYTES;

    fn encode(msg: &ClipboardMessage) -> Result<Vec<u8>, CodecError> {
        encode_clipboard(msg)
    }

    fn decode(payload: &[u8]) -> Result<ClipboardMessage, CodecError> {
        decode_clipboard_payload(payload)
    }

    fn hello(hello: Hello) -> ClipboardMessage {
        ClipboardMessage::Hello(hello)
    }

    fn reject(code: WireErrorCode, local_version: ProtocolVersion) -> ClipboardMessage {
        ClipboardMessage::HelloReject {
            code,
            local_version,
        }
    }

    fn hello_step(msg: ClipboardMessage) -> HelloStep {
        match msg {
            ClipboardMessage::Hello(hello) => HelloStep::Hello(hello),
            ClipboardMessage::HelloReject { code, .. } => HelloStep::Reject(code),
            _ => HelloStep::Other,
        }
    }
}

/// The file-transfer channel on `yoink/1` (phase-5 plan P5-T3): opened by
/// the PC that wants the files of a copy, for one paste.
struct TransferKind;

impl ChannelKind for TransferKind {
    type Msg = TransferMessage;
    const ALPN: Alpn = Alpn::Yoink;
    const TAG: u8 = 5;
    const REQUIRED_CAPS: Capabilities = Capabilities::FILES;
    const MAX_FRAME_PAYLOAD: usize = yoink_proto::MAX_TRANSFER_FRAME_BYTES;

    fn encode(msg: &TransferMessage) -> Result<Vec<u8>, CodecError> {
        encode_transfer(msg)
    }

    fn decode(payload: &[u8]) -> Result<TransferMessage, CodecError> {
        decode_transfer_payload(payload)
    }

    fn hello(hello: Hello) -> TransferMessage {
        TransferMessage::Hello(hello)
    }

    fn reject(code: WireErrorCode, local_version: ProtocolVersion) -> TransferMessage {
        TransferMessage::HelloReject {
            code,
            local_version,
        }
    }

    fn hello_step(msg: TransferMessage) -> HelloStep {
        match msg {
            TransferMessage::Hello(hello) => HelloStep::Hello(hello),
            TransferMessage::HelloReject { code, .. } => HelloStep::Reject(code),
            _ => HelloStep::Other,
        }
    }
}

/// The channel of one window that is shown on another PC (phase 6), `yoink/1`:
/// opened by the PC that has the window.
struct WindowKind;

impl ChannelKind for WindowKind {
    type Msg = WindowMessage;
    const ALPN: Alpn = Alpn::Yoink;
    const TAG: u8 = 6;
    const REQUIRED_CAPS: Capabilities = Capabilities::WINDOWS;
    const MAX_FRAME_PAYLOAD: usize = yoink_proto::MAX_WINDOW_FRAME_BYTES;

    fn encode(msg: &WindowMessage) -> Result<Vec<u8>, CodecError> {
        encode_window(msg)
    }

    fn decode(payload: &[u8]) -> Result<WindowMessage, CodecError> {
        decode_window_payload(payload)
    }

    fn hello(hello: Hello) -> WindowMessage {
        WindowMessage::Hello(hello)
    }

    fn reject(code: WireErrorCode, local_version: ProtocolVersion) -> WindowMessage {
        WindowMessage::HelloReject {
            code,
            local_version,
        }
    }

    fn hello_step(msg: WindowMessage) -> HelloStep {
        match msg {
            WindowMessage::Hello(hello) => HelloStep::Hello(hello),
            WindowMessage::HelloReject { code, .. } => HelloStep::Reject(code),
            _ => HelloStep::Other,
        }
    }
}

/// Writes whole frames to a stream.
struct FrameWriter {
    /// The stream.
    send: quinn::SendStream,
}

impl FrameWriter {
    /// Writes one already-framed message.
    async fn write_frame(&mut self, framed: &[u8]) -> Result<(), TransportError> {
        self.send.write_all(framed).await.map_err(write_error)
    }

    /// Ends the stream after everything written so far.
    fn finish(&mut self) -> Result<(), TransportError> {
        self.send
            .finish()
            .map_err(|_| TransportError::Stream("stream already finished".to_owned()))
    }
}

/// Reads whole frames from a stream, checking the length first.
struct FrameReader {
    /// The stream.
    recv: quinn::RecvStream,
    /// The largest payload this channel accepts.
    max_payload: usize,
}

impl FrameReader {
    /// The next frame's payload; `None` if the stream ended cleanly before
    /// a header. The length is checked before the body is allocated.
    async fn read_payload(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        let mut header = [0u8; FRAME_HEADER_LEN];
        match self.recv.read_exact(&mut header).await {
            Ok(()) => {}
            Err(ReadExactError::FinishedEarly(0)) => return Ok(None),
            Err(ReadExactError::FinishedEarly(_)) => {
                return Err(TransportError::Stream(
                    "stream ended inside a frame header".to_owned(),
                ));
            }
            Err(ReadExactError::ReadError(e)) => return Err(read_error(e)),
        }
        let len = check_frame_len_within(header, self.max_payload)?;
        let mut body = vec![0u8; len];
        match self.recv.read_exact(&mut body).await {
            Ok(()) => Ok(Some(body)),
            Err(ReadExactError::FinishedEarly(_)) => Err(TransportError::Stream(
                "stream ended inside a frame body".to_owned(),
            )),
            Err(ReadExactError::ReadError(e)) => Err(read_error(e)),
        }
    }
}

/// Sends typed messages of one channel kind.
struct TypedSender<K> {
    /// The framed stream.
    writer: FrameWriter,
    /// The channel kind.
    kind: PhantomData<fn() -> K>,
}

impl<K: ChannelKind> TypedSender<K> {
    /// Wraps a stream.
    fn new(send: quinn::SendStream) -> Self {
        Self {
            writer: FrameWriter { send },
            kind: PhantomData,
        }
    }

    /// Encodes and sends one message.
    async fn send(&mut self, msg: &K::Msg) -> Result<(), TransportError> {
        let framed = K::encode(msg)?;
        self.writer.write_frame(&framed).await
    }

    /// Ends the stream.
    fn finish(&mut self) -> Result<(), TransportError> {
        self.writer.finish()
    }
}

/// Receives typed messages of one channel kind.
struct TypedReceiver<K> {
    /// The framed stream.
    reader: FrameReader,
    /// The channel kind.
    kind: PhantomData<fn() -> K>,
}

impl<K: ChannelKind> TypedReceiver<K> {
    /// Wraps a stream.
    fn new(recv: quinn::RecvStream) -> Self {
        Self {
            reader: FrameReader {
                recv,
                max_payload: K::MAX_FRAME_PAYLOAD,
            },
            kind: PhantomData,
        }
    }

    /// The next validated message; `None` when the peer finished cleanly.
    async fn recv(&mut self) -> Result<Option<K::Msg>, TransportError> {
        match self.reader.read_payload().await? {
            Some(payload) => Ok(Some(K::decode(&payload)?)),
            None => Ok(None),
        }
    }
}

/// Sends [`ControlMessage`]s on a `yoink/1` control channel.
pub struct ControlSender(TypedSender<ControlKind>);

/// Receives [`ControlMessage`]s on a `yoink/1` control channel.
pub struct ControlReceiver(TypedReceiver<ControlKind>);

/// Sends [`PairMessage`]s on a `yoink-pair/1` channel.
pub struct PairSender(TypedSender<PairKind>);

/// Receives [`PairMessage`]s on a `yoink-pair/1` channel.
pub struct PairReceiver(TypedReceiver<PairKind>);

/// Sends [`InputMessage`]s on a `yoink/1` input channel.
pub struct InputSender(TypedSender<InputKind>);

/// Receives [`InputMessage`]s on a `yoink/1` input channel.
pub struct InputReceiver(TypedReceiver<InputKind>);

/// Sends [`ClipboardMessage`]s on a `yoink/1` clipboard-fetch channel.
pub struct ClipboardSender(TypedSender<ClipboardKind>);

/// Receives [`ClipboardMessage`]s on a `yoink/1` clipboard-fetch channel.
pub struct ClipboardReceiver(TypedReceiver<ClipboardKind>);

/// Sends [`TransferMessage`]s on a `yoink/1` file-transfer channel.
pub struct TransferSender(TypedSender<TransferKind>);

/// Receives [`TransferMessage`]s on a `yoink/1` file-transfer channel.
pub struct TransferReceiver(TypedReceiver<TransferKind>);

/// Sends [`WindowMessage`]s on the `yoink/1` channel of a window.
pub struct WindowSender(TypedSender<WindowKind>);

/// Receives [`WindowMessage`]s on the `yoink/1` channel of a window.
pub struct WindowReceiver(TypedReceiver<WindowKind>);

/// One accepted stream after [`PeerConnection::accept_any_channel`]
/// sorted it by tag — the channel halves and the peer's `Hello`.
pub enum AcceptedChannel {
    /// A peer-opened input channel.
    Input(InputSender, InputReceiver, Hello),
    /// A peer-opened clipboard-fetch channel.
    Clipboard(ClipboardSender, ClipboardReceiver, Hello),
    /// A peer-opened file-transfer channel.
    Transfer(TransferSender, TransferReceiver, Hello),
    /// The channel of a window that the peer shows here.
    Window(WindowSender, WindowReceiver, Hello),
}

/// Implements `Debug` without fields for a channel half.
macro_rules! opaque_debug {
    ($($name:ident),*) => {
        $(impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        })*
    };
}

opaque_debug!(
    ControlSender,
    ControlReceiver,
    PairSender,
    PairReceiver,
    InputSender,
    InputReceiver,
    ClipboardSender,
    ClipboardReceiver,
    TransferSender,
    TransferReceiver,
    WindowSender,
    WindowReceiver,
    AcceptedChannel
);

impl ControlSender {
    /// Sends one message after checking its limits.
    pub async fn send(&mut self, msg: &ControlMessage) -> Result<(), TransportError> {
        self.0.send(msg).await
    }

    /// Ends the channel; the peer's receiver then returns `None`.
    pub fn finish(&mut self) -> Result<(), TransportError> {
        self.0.finish()
    }
}

impl ControlReceiver {
    /// The next validated, sanitised message; `None` when the peer
    /// finished the channel cleanly.
    pub async fn recv(&mut self) -> Result<Option<ControlMessage>, TransportError> {
        self.0.recv().await
    }
}

impl PairSender {
    /// Sends one message after checking its limits.
    pub async fn send(&mut self, msg: &PairMessage) -> Result<(), TransportError> {
        self.0.send(msg).await
    }

    /// Ends the channel; the peer's receiver then returns `None`.
    pub fn finish(&mut self) -> Result<(), TransportError> {
        self.0.finish()
    }
}

impl PairReceiver {
    /// The next validated, sanitised message; `None` when the peer
    /// finished the channel cleanly.
    pub async fn recv(&mut self) -> Result<Option<PairMessage>, TransportError> {
        self.0.recv().await
    }
}

impl InputSender {
    /// Sends one message after checking its limits.
    pub async fn send(&mut self, msg: &InputMessage) -> Result<(), TransportError> {
        self.0.send(msg).await
    }

    /// Ends the channel; the peer's receiver then returns `None`.
    pub fn finish(&mut self) -> Result<(), TransportError> {
        self.0.finish()
    }
}

impl InputReceiver {
    /// The next validated message; `None` when the peer finished the
    /// channel cleanly.
    pub async fn recv(&mut self) -> Result<Option<InputMessage>, TransportError> {
        self.0.recv().await
    }
}

impl ClipboardSender {
    /// Sends one message after checking its limits.
    pub async fn send(&mut self, msg: &ClipboardMessage) -> Result<(), TransportError> {
        self.0.send(msg).await
    }

    /// Ends the channel; the peer's receiver then returns `None`.
    pub fn finish(&mut self) -> Result<(), TransportError> {
        self.0.finish()
    }
}

impl ClipboardReceiver {
    /// The next validated message; `None` when the peer finished the
    /// channel cleanly.
    pub async fn recv(&mut self) -> Result<Option<ClipboardMessage>, TransportError> {
        self.0.recv().await
    }
}

impl TransferSender {
    /// Sends one message after checking its limits.
    pub async fn send(&mut self, msg: &TransferMessage) -> Result<(), TransportError> {
        self.0.send(msg).await
    }

    /// Lets everything else on the connection go first.
    pub fn go_last(&self) {
        let _ = self.0.writer.send.set_priority(FILES_PRIORITY);
    }

    /// Ends the channel; the peer's receiver then returns `None`.
    pub fn finish(&mut self) -> Result<(), TransportError> {
        self.0.finish()
    }

    /// Ends the channel at once, with what is still on its way thrown
    /// away; the peer's receiver then fails with
    /// [`TransportError::Cancelled`].
    pub fn cancel(&mut self) {
        let _ = self.0.writer.send.reset(VarInt::from_u32(ERR_CANCELLED));
    }
}

impl TransferReceiver {
    /// The next validated message; `None` when the peer finished the
    /// channel cleanly.
    pub async fn recv(&mut self) -> Result<Option<TransferMessage>, TransportError> {
        self.0.recv().await
    }
}

impl WindowSender {
    /// Sends one message after checking its limits.
    pub async fn send(&mut self, msg: &WindowMessage) -> Result<(), TransportError> {
        self.0.send(msg).await
    }

    /// Lets the mouse, the keyboard and the clipboard go first.
    pub fn go_later(&self) {
        let _ = self.0.writer.send.set_priority(PICTURES_PRIORITY);
    }

    /// Ends the channel, and waits until the peer has everything that was
    /// sent. Its receiver then returns `None`.
    pub async fn finish_and_wait(&mut self) -> Result<(), TransportError> {
        self.0.finish()?;
        let done = self.0.writer.send.stopped().await;
        done.map(drop)
            .map_err(|e| TransportError::Stream(e.to_string()))
    }
}

impl WindowReceiver {
    /// The next validated message; `None` when the peer finished the
    /// channel cleanly.
    pub async fn recv(&mut self) -> Result<Option<WindowMessage>, TransportError> {
        self.0.recv().await
    }
}

impl PeerConnection {
    /// Reads the negotiated ALPN and the peer certificate of a connection
    /// whose handshake just completed. Closes it on failure.
    fn from_established(conn: quinn::Connection) -> Result<Self, TransportError> {
        match Self::inspect(&conn) {
            Ok((alpn, peer_fp, peer_device_id)) => Ok(Self {
                peer_fp,
                peer_device_id,
                alpn,
                remote_addr: conn.remote_address(),
                conn,
            }),
            Err(e) => {
                conn.close(VarInt::from_u32(ERR_PROTOCOL), b"bad handshake");
                Err(e)
            }
        }
    }

    /// The ALPN, certificate fingerprint and device id of `conn`.
    fn inspect(
        conn: &quinn::Connection,
    ) -> Result<(Alpn, CertFingerprint, DeviceId), TransportError> {
        let alpn = conn
            .handshake_data()
            .and_then(|data| data.downcast::<HandshakeData>().ok())
            .and_then(|data| data.protocol)
            .and_then(|protocol| Alpn::from_bytes(&protocol))
            .ok_or(TransportError::UnknownAlpn)?;
        let chain = conn
            .peer_identity()
            .and_then(|id| id.downcast::<Vec<CertificateDer<'static>>>().ok())
            .ok_or_else(|| TransportError::Tls("peer presented no certificate".to_owned()))?;
        let leaf = chain
            .first()
            .ok_or_else(|| TransportError::Tls("peer presented no certificate".to_owned()))?;
        let fp = cert_fingerprint_of(leaf.as_ref());
        let device_id = device_id_of_cert(leaf.as_ref())?;
        Ok((alpn, fp, device_id))
    }

    /// Opens the control channel (dialer side): sends `local_hello`, then
    /// reads and checks the peer's. `yoink/1` only.
    pub async fn open_control(
        &self,
        local_hello: &Hello,
    ) -> Result<(ControlSender, ControlReceiver, Hello), TransportError> {
        let (tx, rx, hello) = self.open_channel::<ControlKind>(local_hello).await?;
        Ok((ControlSender(tx), ControlReceiver(rx), hello))
    }

    /// Accepts the control channel (acceptor side): reads and checks the
    /// peer's `Hello`, then replies with `local_hello`. `yoink/1` only. If
    /// the dialer refuses our `Hello`, its `HelloReject` arrives as the
    /// first message on the receiver and the connection closes.
    pub async fn accept_control(
        &self,
        local_hello: &Hello,
    ) -> Result<(ControlSender, ControlReceiver, Hello), TransportError> {
        let (tx, rx, hello) = self.accept_channel::<ControlKind>(local_hello).await?;
        Ok((ControlSender(tx), ControlReceiver(rx), hello))
    }

    /// Opens the pairing channel (dialer side). `yoink-pair/1` only; see
    /// [`open_control`](Self::open_control).
    pub async fn open_pair(
        &self,
        local_hello: &Hello,
    ) -> Result<(PairSender, PairReceiver, Hello), TransportError> {
        let (tx, rx, hello) = self.open_channel::<PairKind>(local_hello).await?;
        Ok((PairSender(tx), PairReceiver(rx), hello))
    }

    /// Accepts the pairing channel (acceptor side). `yoink-pair/1` only;
    /// see [`accept_control`](Self::accept_control).
    pub async fn accept_pair(
        &self,
        local_hello: &Hello,
    ) -> Result<(PairSender, PairReceiver, Hello), TransportError> {
        let (tx, rx, hello) = self.accept_channel::<PairKind>(local_hello).await?;
        Ok((PairSender(tx), PairReceiver(rx), hello))
    }

    /// Opens the input channel (controller side): a second bidirectional
    /// stream on the same connection, running the same `Hello` exchange
    /// as [`open_control`](Self::open_control). `yoink/1` only. Motion
    /// does not use this stream; it rides [`send_datagram`](Self::send_datagram).
    ///
    /// Both `Hello`s must advertise `Capabilities::INPUT` (protocol
    /// 1.3): a local `Hello` without it fails before a stream opens; a
    /// peer `Hello` without it is refused at the `Hello` with a
    /// channel-scoped `HelloReject` — the connection stays up.
    pub async fn open_input(
        &self,
        local_hello: &Hello,
    ) -> Result<(InputSender, InputReceiver, Hello), TransportError> {
        let (tx, rx, hello) = self.open_channel::<InputKind>(local_hello).await?;
        Ok((InputSender(tx), InputReceiver(rx), hello))
    }

    /// Accepts the input channel (target side); see
    /// [`accept_control`](Self::accept_control) and
    /// [`open_input`](Self::open_input).
    pub async fn accept_input(
        &self,
        local_hello: &Hello,
    ) -> Result<(InputSender, InputReceiver, Hello), TransportError> {
        let (tx, rx, hello) = self.accept_channel::<InputKind>(local_hello).await?;
        Ok((InputSender(tx), InputReceiver(rx), hello))
    }

    /// Opens a clipboard-fetch channel (offerer side): a short-lived
    /// stream answering one `ClipboardFetch`, running the same `Hello`
    /// exchange as [`open_control`](Self::open_control). `yoink/1` only.
    ///
    /// Both `Hello`s must advertise `Capabilities::CLIPBOARD`
    /// (protocol 1.5): a local `Hello` without it fails before a stream
    /// opens; a peer `Hello` without it is refused at the `Hello` with a
    /// channel-scoped `HelloReject` — the connection stays up.
    pub async fn open_clipboard(
        &self,
        local_hello: &Hello,
    ) -> Result<(ClipboardSender, ClipboardReceiver, Hello), TransportError> {
        let (tx, rx, hello) = self.open_channel::<ClipboardKind>(local_hello).await?;
        Ok((ClipboardSender(tx), ClipboardReceiver(rx), hello))
    }

    /// Accepts a clipboard-fetch channel (fetcher side); see
    /// [`accept_control`](Self::accept_control) and
    /// [`open_clipboard`](Self::open_clipboard).
    pub async fn accept_clipboard(
        &self,
        local_hello: &Hello,
    ) -> Result<(ClipboardSender, ClipboardReceiver, Hello), TransportError> {
        let (tx, rx, hello) = self.accept_channel::<ClipboardKind>(local_hello).await?;
        Ok((ClipboardSender(tx), ClipboardReceiver(rx), hello))
    }

    /// Opens a file-transfer channel to the PC that has the files, running
    /// the same `Hello` exchange as [`open_control`](Self::open_control).
    /// `yoink/1` only; both `Hello`s must advertise `Capabilities::FILES`.
    /// The other side takes it from
    /// [`accept_any_channel`](Self::accept_any_channel).
    pub async fn open_transfer(
        &self,
        local_hello: &Hello,
    ) -> Result<(TransferSender, TransferReceiver, Hello), TransportError> {
        let (tx, rx, hello) = self.open_channel::<TransferKind>(local_hello).await?;
        Ok((TransferSender(tx), TransferReceiver(rx), hello))
    }

    /// Opens the channel of a window to the PC that is to show it, running the
    /// same `Hello` exchange as [`open_control`](Self::open_control).
    /// `yoink/1` only; both `Hello`s must advertise `Capabilities::WINDOWS`.
    /// The other side takes it from
    /// [`accept_any_channel`](Self::accept_any_channel).
    pub async fn open_window(
        &self,
        local_hello: &Hello,
    ) -> Result<(WindowSender, WindowReceiver, Hello), TransportError> {
        let (tx, rx, hello) = self.open_channel::<WindowKind>(local_hello).await?;
        Ok((WindowSender(tx), WindowReceiver(rx), hello))
    }

    /// Fails unless the connection negotiated `expected`.
    fn require_alpn(&self, expected: Alpn) -> Result<(), TransportError> {
        if self.alpn == expected {
            Ok(())
        } else {
            Err(TransportError::WrongAlpn {
                got: self.alpn,
                expected,
            })
        }
    }

    /// Dialer side of the `Hello` exchange: writes the channel tag,
    /// then `Hello`.
    async fn open_channel<K: ChannelKind>(
        &self,
        local_hello: &Hello,
    ) -> Result<(TypedSender<K>, TypedReceiver<K>, Hello), TransportError> {
        self.require_alpn(K::ALPN)?;
        self.require_caps::<K>(local_hello)?;
        let (mut send, recv) = self.conn.open_bi().await?;
        send.write_all(&[K::TAG]).await.map_err(write_error)?;
        let mut tx = TypedSender::<K>::new(send);
        let mut rx = TypedReceiver::<K>::new(recv);
        tx.send(&K::hello(local_hello.clone())).await?;
        let peer = self.read_peer_hello(&mut tx, &mut rx, local_hello).await?;
        if !peer.capabilities.contains(K::REQUIRED_CAPS) {
            // The peer's Hello does not offer what this channel needs:
            // refuse the stream, not the connection.
            self.refuse_channel::<K>(
                &mut tx,
                WireErrorCode::ProtocolViolation,
                local_hello.version,
            )
            .await;
            return Err(TransportError::MissingCapability(K::REQUIRED_CAPS));
        }
        Ok((tx, rx, peer))
    }

    /// Acceptor side of the `Hello` exchange: checks the channel tag,
    /// reads the peer's `Hello`, replies with ours.
    async fn accept_channel<K: ChannelKind>(
        &self,
        local_hello: &Hello,
    ) -> Result<(TypedSender<K>, TypedReceiver<K>, Hello), TransportError> {
        self.require_alpn(K::ALPN)?;
        self.require_caps::<K>(local_hello)?;
        let (send, recv, tag) = self.accept_tagged_stream().await?;
        if tag != K::TAG {
            return Err(wrong_tag(send, recv));
        }
        self.accept_typed::<K>(send, recv, local_hello).await
    }

    /// Accepts the next bidirectional stream and reads its channel
    /// tag. Kind-agnostic: the caller picks the `ChannelKind` by tag.
    async fn accept_tagged_stream(
        &self,
    ) -> Result<(quinn::SendStream, quinn::RecvStream, u8), TransportError> {
        let (send, mut recv) = self.conn.accept_bi().await?;
        let mut tag = [0u8; 1];
        match recv.read_exact(&mut tag).await {
            Ok(()) => {}
            Err(ReadExactError::FinishedEarly(_)) => {
                return Err(TransportError::Stream(
                    "stream ended before the channel tag".to_owned(),
                ));
            }
            Err(ReadExactError::ReadError(e)) => return Err(read_error(e)),
        }
        Ok((send, recv, tag[0]))
    }

    /// Accepts the next stream and dispatches on its channel tag —
    /// the single entry point when one connection may receive several
    /// channel kinds (input + clipboard share a link). `accept_bi`
    /// calls race, so two kind-specific accept loops on one
    /// connection can eat each other's streams; this keeps exactly one
    /// task accepting. An unknown tag resets the stream loudly.
    pub async fn accept_any_channel(
        &self,
        local_hello: &Hello,
    ) -> Result<AcceptedChannel, TransportError> {
        self.require_alpn(Alpn::Yoink)?;
        let (send, recv, tag) = self.accept_tagged_stream().await?;
        match tag {
            InputKind::TAG => self
                .accept_typed::<InputKind>(send, recv, local_hello)
                .await
                .map(|(tx, rx, peer)| {
                    AcceptedChannel::Input(InputSender(tx), InputReceiver(rx), peer)
                }),
            ClipboardKind::TAG => self
                .accept_typed::<ClipboardKind>(send, recv, local_hello)
                .await
                .map(|(tx, rx, peer)| {
                    AcceptedChannel::Clipboard(ClipboardSender(tx), ClipboardReceiver(rx), peer)
                }),
            TransferKind::TAG => self
                .accept_typed::<TransferKind>(send, recv, local_hello)
                .await
                .map(|(tx, rx, peer)| {
                    AcceptedChannel::Transfer(TransferSender(tx), TransferReceiver(rx), peer)
                }),
            WindowKind::TAG => self
                .accept_typed::<WindowKind>(send, recv, local_hello)
                .await
                .map(|(tx, rx, peer)| {
                    AcceptedChannel::Window(WindowSender(tx), WindowReceiver(rx), peer)
                }),
            _ => Err(wrong_tag(send, recv)),
        }
    }

    /// The accept flow after the stream and tag are known: checks our
    /// capabilities for `K`, exchanges `Hello`s, returns the halves.
    async fn accept_typed<K: ChannelKind>(
        &self,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
        local_hello: &Hello,
    ) -> Result<(TypedSender<K>, TypedReceiver<K>, Hello), TransportError> {
        self.require_caps::<K>(local_hello)?;
        let mut tx = TypedSender::<K>::new(send);
        let mut rx = TypedReceiver::<K>::new(recv);
        let peer = self.read_peer_hello(&mut tx, &mut rx, local_hello).await?;
        if !peer.capabilities.contains(K::REQUIRED_CAPS) {
            self.refuse_channel::<K>(
                &mut tx,
                WireErrorCode::ProtocolViolation,
                local_hello.version,
            )
            .await;
            return Err(TransportError::MissingCapability(K::REQUIRED_CAPS));
        }
        tx.send(&K::hello(local_hello.clone())).await?;
        Ok((tx, rx, peer))
    }

    /// Fails unless `local_hello` advertises the capabilities `K` needs.
    fn require_caps<K: ChannelKind>(&self, local_hello: &Hello) -> Result<(), TransportError> {
        if local_hello.capabilities.contains(K::REQUIRED_CAPS) {
            Ok(())
        } else {
            Err(TransportError::MissingCapability(K::REQUIRED_CAPS))
        }
    }

    /// Sends a `HelloReject` then finishes the send half — a
    /// channel-scoped refusal: the stream dies but, unlike
    /// [`reject`](Self::reject), the connection stays up.
    async fn refuse_channel<K: ChannelKind>(
        &self,
        tx: &mut TypedSender<K>,
        code: WireErrorCode,
        local_version: ProtocolVersion,
    ) {
        if tx.send(&K::reject(code, local_version)).await.is_ok() {
            let _ = tx.finish();
        }
    }

    /// Reads the peer's first message and checks it is a `Hello` for the
    /// device the handshake proved, with a compatible version. On any
    /// failure the connection is closed; a `HelloReject` is sent first
    /// when the peer's `Hello` is refused.
    async fn read_peer_hello<K: ChannelKind>(
        &self,
        tx: &mut TypedSender<K>,
        rx: &mut TypedReceiver<K>,
        local_hello: &Hello,
    ) -> Result<Hello, TransportError> {
        let msg = match rx.recv().await {
            Ok(Some(msg)) => msg,
            Ok(None) => {
                self.close(ERR_PROTOCOL, b"no hello");
                return Err(TransportError::Stream(
                    "stream ended before the hello".to_owned(),
                ));
            }
            Err(e) => {
                self.close(ERR_PROTOCOL, b"bad hello");
                return Err(e);
            }
        };
        let peer = match K::hello_step(msg) {
            HelloStep::Hello(peer) => peer,
            HelloStep::Reject(code) => {
                tracing::debug!(peer = %self.peer_fp.prefix_hex(), ?code, "peer refused our hello");
                self.close(ERR_NORMAL, b"hello rejected");
                return Err(TransportError::Rejected(code));
            }
            HelloStep::Other => {
                let code = WireErrorCode::ProtocolViolation;
                self.reject(tx, code, local_hello.version, ERR_PROTOCOL)
                    .await;
                return Err(TransportError::UnexpectedMessage("hello"));
            }
        };
        if peer.device.cert_fp != self.peer_fp || peer.device.id != self.peer_device_id {
            tracing::debug!(
                peer = %self.peer_fp.prefix_hex(),
                "hello does not match the peer certificate"
            );
            let code = WireErrorCode::ProtocolViolation;
            self.reject(tx, code, local_hello.version, ERR_PROTOCOL)
                .await;
            return Err(TransportError::Rejected(code));
        }
        if let Err(code) = peer.check_compatible(local_hello.version, local_hello.capabilities) {
            tracing::debug!(peer = %self.peer_fp.prefix_hex(), ?code, "incompatible hello");
            self.reject(tx, code, local_hello.version, ERR_VERSION)
                .await;
            return Err(TransportError::Rejected(code));
        }
        tracing::debug!(
            peer = %self.peer_fp.prefix_hex(),
            name = %peer.device.name,
            version = ?peer.version,
            "hello received"
        );
        Ok(peer)
    }

    /// Sends a `HelloReject`, gives it a bounded time to reach the peer,
    /// then closes the connection with `close_code`.
    async fn reject<K: ChannelKind>(
        &self,
        tx: &mut TypedSender<K>,
        code: WireErrorCode,
        local_version: ProtocolVersion,
        close_code: u32,
    ) {
        // Best effort: the peer may already be gone.
        if tx.send(&K::reject(code, local_version)).await.is_ok() && tx.finish().is_ok() {
            let flushed = tx.writer.send.stopped();
            // Either outcome (acknowledged, stopped, timed out) ends the wait.
            let _ = tokio::time::timeout(REJECT_FLUSH_TIMEOUT, flushed).await;
        }
        self.close(close_code, b"hello rejected");
    }

    /// Waits until the connection is closed and returns why.
    pub async fn closed(&self) -> quinn::ConnectionError {
        self.conn.closed().await
    }

    /// An id for this connection, unique among the connections alive in
    /// this process and fixed for its lifetime. Local only: the peer's id
    /// for the same connection differs.
    pub fn stable_id(&self) -> usize {
        self.conn.stable_id()
    }

    /// How long it takes to the peer and back, as an average of the last times.
    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }

    /// Why the connection closed, or `None` while it is open.
    pub fn close_reason(&self) -> Option<quinn::ConnectionError> {
        self.conn.close_reason()
    }

    /// Closes the connection with an application close code (one of the
    /// `ERR_*` constants) and a short fixed reason.
    pub fn close(&self, code: u32, reason: &[u8]) {
        self.conn.close(VarInt::from_u32(code), reason);
    }

    /// Sends one unreliable datagram of at most [`MAX_DATAGRAM_BYTES`].
    pub fn send_datagram(&self, payload: &[u8]) -> Result<(), TransportError> {
        if payload.len() > MAX_DATAGRAM_BYTES {
            return Err(TransportError::Datagram("payload over MAX_DATAGRAM_BYTES"));
        }
        self.conn
            .send_datagram(payload.to_vec().into())
            .map_err(|e| match e {
                quinn::SendDatagramError::ConnectionLost(c) => TransportError::Connection(c),
                quinn::SendDatagramError::TooLarge => {
                    TransportError::Datagram("too large for the current path")
                }
                quinn::SendDatagramError::UnsupportedByPeer => {
                    TransportError::Datagram("not supported by the peer")
                }
                quinn::SendDatagramError::Disabled => TransportError::Datagram("disabled"),
            })
    }

    /// The next datagram from the peer. Datagrams over
    /// [`MAX_DATAGRAM_BYTES`] are dropped (invariant I8).
    pub async fn read_datagram(&self) -> Result<Vec<u8>, TransportError> {
        loop {
            let datagram = self.conn.read_datagram().await?;
            if datagram.len() <= MAX_DATAGRAM_BYTES {
                return Ok(datagram.to_vec());
            }
            tracing::trace!(len = datagram.len(), "dropping oversized datagram");
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::future::Future;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use yoink_proto::{
        Capabilities, CertFingerprint, CodecError, ControlMessage, DeviceId, EnterAnswer, Hello,
        InputMessage, MotionDatagram, PairMessage, ProtocolVersion, WireDeviceInfo, WireErrorCode,
        decode_motion, encode_motion,
    };
    use yoink_testkit::FakeClock;

    use super::*;
    use crate::identity::DeviceIdentity;

    /// Guard against a hang; never used for timing.
    const GUARD: Duration = Duration::from_secs(10);

    async fn guard<F: Future>(f: F) -> F::Output {
        tokio::time::timeout(GUARD, f)
            .await
            .expect("operation hung past the test guard")
    }

    fn identity() -> DeviceIdentity {
        DeviceIdentity::generate(&FakeClock::new(1_700_000_000)).unwrap()
    }

    fn loopback() -> SocketAddr {
        "127.0.0.1:0".parse().unwrap()
    }

    fn hello_for(id: &DeviceIdentity, name: &str) -> Hello {
        Hello {
            version: ProtocolVersion::V1,
            capabilities: Capabilities::default(),
            device: WireDeviceInfo {
                id: id.device_id(),
                cert_fp: id.cert_fingerprint(),
                name: name.to_owned(),
            },
        }
    }

    /// One endpoint with its identity and pins.
    struct Node {
        id: DeviceIdentity,
        pins: PinSet,
        ep: TransportEndpoint,
        hello: Hello,
    }

    impl Node {
        fn new() -> Self {
            let id = identity();
            let pins = PinSet::new();
            let ep = TransportEndpoint::bind(loopback(), &id, pins.clone()).unwrap();
            let hello = hello_for(&id, "node");
            Self {
                id,
                pins,
                ep,
                hello,
            }
        }

        fn addr(&self) -> SocketAddr {
            self.ep.local_addr().unwrap()
        }

        fn fp(&self) -> CertFingerprint {
            self.id.cert_fingerprint()
        }

        fn hello(&self) -> &Hello {
            &self.hello
        }
    }

    /// Dials `server` from `client` while `server` accepts.
    async fn connect(
        client: &Node,
        server: &Node,
        alpn: Alpn,
        expected: Option<CertFingerprint>,
    ) -> (
        Result<PeerConnection, TransportError>,
        Result<PeerConnection, TransportError>,
    ) {
        let (dialed, accepted) = guard(async {
            tokio::join!(
                client.ep.dial(server.addr(), alpn, expected),
                server.ep.accept()
            )
        })
        .await;
        (dialed, accepted.expect("endpoint closed"))
    }

    /// Two mutually pinned nodes with an established `yoink/1` connection.
    async fn pinned_pair() -> (Node, Node, PeerConnection, PeerConnection) {
        let client = Node::new();
        let server = Node::new();
        client.pins.insert(server.fp());
        server.pins.insert(client.fp());
        let (c, s) = connect(&client, &server, Alpn::Yoink, Some(server.fp())).await;
        (client, server, c.unwrap(), s.unwrap())
    }

    /// Two nodes with an established `yoink-pair/1` connection.
    async fn pairing_pair() -> (Node, Node, PeerConnection, PeerConnection) {
        let client = Node::new();
        let server = Node::new();
        let (c, s) = connect(&client, &server, Alpn::Pair, None).await;
        (client, server, c.unwrap(), s.unwrap())
    }

    fn app_close_code(err: &quinn::ConnectionError) -> Option<u64> {
        match err {
            quinn::ConnectionError::ApplicationClosed(c) => Some(c.error_code.into_inner()),
            _ => None,
        }
    }

    #[tokio::test]
    async fn pair_alpn_accepts_unpinned_self_signed_cert_and_records_fingerprint() {
        let (client, server, c, s) = pairing_pair().await;
        assert!(client.pins.is_empty() && server.pins.is_empty());

        assert_eq!(c.alpn, Alpn::Pair);
        assert_eq!(s.alpn, Alpn::Pair);
        assert_eq!(c.peer_fp, server.fp());
        assert_eq!(c.peer_device_id, server.id.device_id());
        assert_eq!(s.peer_fp, client.fp());
        assert_eq!(s.peer_device_id, client.id.device_id());
        assert_eq!(c.remote_addr, server.addr());

        let (opened, accepted) = guard(async {
            tokio::join!(c.open_pair(client.hello()), s.accept_pair(server.hello()))
        })
        .await;
        let (mut ctx, _crx, server_hello) = opened.unwrap();
        let (_stx, mut srx, client_hello) = accepted.unwrap();
        assert_eq!(&server_hello, server.hello());
        assert_eq!(&client_hello, client.hello());

        // The channel carries pairing messages after the Hello.
        let msg = PairMessage::KeyConfirm { mac: [9; 32] };
        guard(ctx.send(&msg)).await.unwrap();
        assert_eq!(guard(srx.recv()).await.unwrap(), Some(msg));

        // An expected fingerprint that does not match refuses the server.
        let wrong = Some(client.fp());
        let (dialed, accepted) = connect(&client, &server, Alpn::Pair, wrong).await;
        assert!(dialed.is_err());
        assert!(accepted.is_err());
        // The right one is accepted.
        let (dialed, accepted) = connect(&client, &server, Alpn::Pair, Some(server.fp())).await;
        assert_eq!(dialed.unwrap().peer_fp, server.fp());
        assert_eq!(accepted.unwrap().peer_fp, client.fp());
    }

    #[tokio::test]
    async fn yoink_alpn_refuses_unpinned_server_and_unpinned_client() {
        // The client has not pinned the server.
        let client = Node::new();
        let server = Node::new();
        server.pins.insert(client.fp());
        let (dialed, accepted) = connect(&client, &server, Alpn::Yoink, None).await;
        assert!(dialed.is_err(), "client must refuse an unpinned server");
        assert!(accepted.is_err());

        // The server has not pinned the client.
        let client = Node::new();
        let server = Node::new();
        client.pins.insert(server.fp());
        let (dialed, accepted) = connect(&client, &server, Alpn::Yoink, None).await;
        match accepted {
            Err(TransportError::UnpinnedPeer(fp)) => assert_eq!(fp, client.fp()),
            other => panic!("expected UnpinnedPeer, got {other:?}"),
        }
        // With TLS 1.3 the client may finish its side of the handshake
        // first; the connection must then be closed by the server.
        if let Ok(conn) = dialed {
            let err = guard(conn.closed()).await;
            assert_eq!(app_close_code(&err), Some(u64::from(ERR_UNPINNED)));
            assert!(guard(conn.open_control(client.hello())).await.is_err());
        }
    }

    #[tokio::test]
    async fn yoink_alpn_succeeds_when_mutually_pinned_and_exchanges_hello() {
        let (client, server, c, s) = pinned_pair().await;
        assert_eq!(c.alpn, Alpn::Yoink);
        assert_eq!(s.alpn, Alpn::Yoink);
        assert_eq!(c.peer_fp, server.fp());
        assert_eq!(s.peer_fp, client.fp());
        assert_eq!(s.peer_device_id, client.id.device_id());

        let (opened, accepted) = guard(async {
            tokio::join!(
                c.open_control(client.hello()),
                s.accept_control(server.hello())
            )
        })
        .await;
        let (mut ctx, mut crx, server_hello) = opened.unwrap();
        let (mut stx, mut srx, client_hello) = accepted.unwrap();
        assert_eq!(&server_hello, server.hello());
        assert_eq!(&client_hello, client.hello());

        guard(ctx.send(&ControlMessage::Ping { seq: 7 }))
            .await
            .unwrap();
        assert_eq!(
            guard(srx.recv()).await.unwrap(),
            Some(ControlMessage::Ping { seq: 7 })
        );
        guard(stx.send(&ControlMessage::Pong { seq: 7 }))
            .await
            .unwrap();
        assert_eq!(
            guard(crx.recv()).await.unwrap(),
            Some(ControlMessage::Pong { seq: 7 })
        );

        // A clean finish reads as the end of the channel.
        ctx.finish().unwrap();
        assert_eq!(guard(srx.recv()).await.unwrap(), None);
    }

    #[tokio::test]
    async fn input_channel_hello_and_roundtrip() {
        let (client, server, c, s) = pinned_pair().await;
        // Both hellos advertise input sharing (protocol 1.3).
        let mut client_hello = client.hello().clone();
        client_hello.capabilities = Capabilities::INPUT;
        let mut server_hello = server.hello().clone();
        server_hello.capabilities = Capabilities::INPUT;

        let (opened, accepted) = guard(async {
            tokio::join!(c.open_input(&client_hello), s.accept_input(&server_hello))
        })
        .await;
        let (mut ctx, mut crx, peer_hello) = opened.unwrap();
        let (mut stx, mut srx, peer_hello_back) = accepted.unwrap();
        assert_eq!(&peer_hello, &server_hello);
        assert_eq!(&peer_hello_back, &client_hello);

        // Ordered input flows on the stream in both directions.
        let enter = InputMessage::Enter {
            session: 1,
            x: 100,
            y: -50,
            held_mods: 0,
        };
        guard(ctx.send(&enter)).await.unwrap();
        assert_eq!(guard(srx.recv()).await.unwrap(), Some(enter));
        let answer = InputMessage::EnterAnswer {
            session: 1,
            answer: EnterAnswer::Granted,
        };
        guard(stx.send(&answer)).await.unwrap();
        assert_eq!(guard(crx.recv()).await.unwrap(), Some(answer));
        let leave = InputMessage::Leave { session: 1 };
        guard(ctx.send(&leave)).await.unwrap();
        assert_eq!(guard(srx.recv()).await.unwrap(), Some(leave));
        ctx.finish().unwrap();
        assert_eq!(guard(srx.recv()).await.unwrap(), None);

        // Motion rides the same connection's datagram lane.
        let motion = MotionDatagram::new(1, 7, 3839, -10);
        c.send_datagram(&encode_motion(&motion).unwrap()).unwrap();
        let payload = guard(s.read_datagram()).await.unwrap();
        assert_eq!(decode_motion(&payload).unwrap(), motion);
    }

    #[tokio::test]
    async fn clipboard_channel_hello_and_roundtrip() {
        let (client, server, c, s) = pinned_pair().await;
        // Both hellos advertise clipboard sharing (protocol 1.5).
        let mut client_hello = client.hello().clone();
        client_hello.capabilities = Capabilities::CLIPBOARD;
        let mut server_hello = server.hello().clone();
        server_hello.capabilities = Capabilities::CLIPBOARD;

        let (opened, accepted) = guard(async {
            tokio::join!(
                c.open_clipboard(&client_hello),
                s.accept_clipboard(&server_hello)
            )
        })
        .await;
        let (mut ctx, _crx, peer_hello) = opened.unwrap();
        let (_stx, mut srx, peer_hello_back) = accepted.unwrap();
        assert_eq!(&peer_hello, &server_hello);
        assert_eq!(&peer_hello_back, &client_hello);

        // The dialer (offerer) sends the typed head, then the payload.
        let head = ClipboardMessage::Head {
            offer_id: 0x9E37_5B1C_D4F2_A8E0,
            format: 4,
        };
        guard(ctx.send(&head)).await.unwrap();
        assert_eq!(guard(srx.recv()).await.unwrap(), Some(head));
        let data = ClipboardMessage::Data {
            bytes: vec![0xAA; 1024],
        };
        guard(ctx.send(&data)).await.unwrap();
        assert_eq!(guard(srx.recv()).await.unwrap(), Some(data));
        ctx.finish().unwrap();
        assert_eq!(guard(srx.recv()).await.unwrap(), None);
    }

    #[tokio::test]
    async fn clipboard_channel_requires_clipboard_capability() {
        // A local Hello without CLIPBOARD fails before a stream opens.
        let (client, _server, c, _s) = pinned_pair().await;
        match c.open_clipboard(client.hello()).await {
            Err(TransportError::MissingCapability(caps)) => {
                assert_eq!(caps, Capabilities::CLIPBOARD);
            }
            other => panic!("expected MissingCapability, got {other:?}"),
        }
        // Same on the acceptor side.
        let (client, server, c, s) = pinned_pair().await;
        let mut client_hello = client.hello().clone();
        client_hello.capabilities = Capabilities::CLIPBOARD;
        let open_fut = c.open_clipboard(&client_hello);
        tokio::pin!(open_fut);
        match s.accept_clipboard(server.hello()).await {
            Err(TransportError::MissingCapability(caps)) => {
                assert_eq!(caps, Capabilities::CLIPBOARD);
            }
            other => panic!("expected MissingCapability, got {other:?}"),
        }
        s.close(ERR_NORMAL, b"test done");
        assert!(guard(open_fut).await.is_err());
    }

    /// A channel both sides can do, one that is cancelled, and a peer
    /// that knows nothing of files.
    #[tokio::test]
    async fn transfer_channel_hello_cancel_and_capability() {
        let (client, server, c, s) = pinned_pair().await;
        let mut client_hello = client.hello().clone();
        client_hello.capabilities = Capabilities::FILES;
        let mut server_hello = server.hello().clone();
        server_hello.capabilities = Capabilities::FILES;
        let (opened, accepted) = guard(async {
            tokio::join!(
                c.open_transfer(&client_hello),
                s.accept_any_channel(&server_hello)
            )
        })
        .await;
        let (mut ctx, mut crx, peer_hello) = opened.unwrap();
        assert_eq!(&peer_hello, &server_hello);
        let Ok(AcceptedChannel::Transfer(mut stx, mut srx, peer_hello)) = accepted else {
            panic!("{accepted:?}");
        };
        assert_eq!(&peer_hello, &client_hello);
        let open = TransferMessage::Open { copy: 7 };
        guard(ctx.send(&open)).await.unwrap();
        assert_eq!(guard(srx.recv()).await.unwrap(), Some(open));
        let block = TransferMessage::Block {
            entry: 0,
            offset: 0,
            bytes: vec![5; yoink_proto::FILE_BLOCK_BYTES],
        };
        stx.go_last();
        guard(stx.send(&block)).await.unwrap();
        assert_eq!(guard(crx.recv()).await.unwrap(), Some(block));
        stx.cancel();
        assert!(matches!(
            guard(crx.recv()).await,
            Err(TransportError::Cancelled)
        ));

        // The other channels of the connection are not affected.
        match c.open_transfer(client.hello()).await {
            Err(TransportError::MissingCapability(caps)) => {
                assert_eq!(caps, Capabilities::FILES);
            }
            other => panic!("expected MissingCapability, got {other:?}"),
        }
        assert!(c.close_reason().is_none());
    }

    /// The channel of a window, and a peer that knows nothing of them.
    #[tokio::test]
    async fn window_channel_hello_and_capability() {
        let (client, server, c, s) = pinned_pair().await;
        let mut client_hello = client.hello().clone();
        client_hello.capabilities = Capabilities::WINDOWS;
        let mut server_hello = server.hello().clone();
        server_hello.capabilities = Capabilities::WINDOWS;
        let (opened, accepted) = guard(async {
            tokio::join!(
                c.open_window(&client_hello),
                s.accept_any_channel(&server_hello)
            )
        })
        .await;
        let (mut ctx, mut crx, peer_hello) = opened.unwrap();
        assert_eq!(&peer_hello, &server_hello);
        let Ok(AcceptedChannel::Window(mut stx, mut srx, peer_hello)) = accepted else {
            panic!("{accepted:?}");
        };
        assert_eq!(&peer_hello, &client_hello);
        ctx.go_later();
        let part = WindowMessage::Part {
            last: true,
            bytes: vec![5; yoink_proto::PICTURE_PART_BYTES],
        };
        guard(ctx.send(&part)).await.unwrap();
        assert_eq!(guard(srx.recv()).await.unwrap(), Some(part));
        let arrived = WindowMessage::Arrived { start_over: false };
        guard(stx.send(&arrived)).await.unwrap();
        assert_eq!(guard(crx.recv()).await.unwrap(), Some(arrived));
        let (done, end) = guard(async { tokio::join!(stx.finish_and_wait(), crx.recv()) }).await;
        assert_eq!((done.unwrap(), end.unwrap()), ((), None));

        // The other channels of the connection are not affected.
        match c.open_window(client.hello()).await {
            Err(TransportError::MissingCapability(caps)) => {
                assert_eq!(caps, Capabilities::WINDOWS);
            }
            other => panic!("expected MissingCapability, got {other:?}"),
        }
        assert!(c.close_reason().is_none());
    }

    #[tokio::test]
    async fn accept_any_channel_sorts_input_and_clipboard() {
        // One acceptor task serves every channel kind on a connection:
        // a peer that opens input and clipboard streams gets each
        // sorted by its tag, in arrival order.
        let (client, server, c, s) = pinned_pair().await;
        let mut client_hello = client.hello().clone();
        client_hello.capabilities = Capabilities(Capabilities::INPUT.0 | Capabilities::CLIPBOARD.0);
        let mut server_hello = server.hello().clone();
        server_hello.capabilities = client_hello.capabilities;

        let (opened_in, accepted_in) = guard(async {
            tokio::join!(
                c.open_input(&client_hello),
                s.accept_any_channel(&server_hello)
            )
        })
        .await;
        opened_in.unwrap();
        match accepted_in.unwrap() {
            AcceptedChannel::Input(_, _, peer_hello) => {
                assert_eq!(&peer_hello, &client_hello);
            }
            other => panic!("expected the input channel, got {other:?}"),
        }

        let (opened_cb, accepted_cb) = guard(async {
            tokio::join!(
                c.open_clipboard(&client_hello),
                s.accept_any_channel(&server_hello)
            )
        })
        .await;
        opened_cb.unwrap();
        match accepted_cb.unwrap() {
            AcceptedChannel::Clipboard(_, _, peer_hello) => {
                assert_eq!(&peer_hello, &client_hello);
            }
            other => panic!("expected the clipboard channel, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn mismatched_alpn_fails_handshake() {
        let client = Node::new();
        let server = Node::new();
        let local = tls::LocalCert::from_identity(&client.id).unwrap();
        let mut crypto =
            tls::client_crypto(&local, Alpn::Pair, &client.pins, Some(server.fp())).unwrap();
        crypto.alpn_protocols = vec![b"bogus/1".to_vec()];
        let quic = quinn::crypto::rustls::QuicClientConfig::try_from(crypto).unwrap();
        let config = quinn::ClientConfig::new(Arc::new(quic));
        let raw = quinn::Endpoint::client(loopback()).unwrap();

        let (dialed, accepted) = guard(async {
            tokio::join!(
                async {
                    match raw.connect_with(config, server.addr(), "yoink.local") {
                        Ok(connecting) => connecting.await.map(|_| ()),
                        Err(e) => panic!("connect_with failed early: {e}"),
                    }
                },
                server.ep.accept()
            )
        })
        .await;
        assert!(dialed.is_err(), "a bogus ALPN must not connect");
        assert!(accepted.expect("endpoint closed").is_err());
    }

    #[tokio::test]
    async fn wrong_alpn_channel_method_rejected() {
        let (client, server, c, s) = pinned_pair().await;
        let wrong = |r: Result<_, TransportError>, got, expected| match r {
            Err(TransportError::WrongAlpn {
                got: g,
                expected: e,
            }) => {
                assert_eq!((g, e), (got, expected));
            }
            Err(other) => panic!("expected WrongAlpn, got {other:?}"),
            Ok(_) => panic!("expected WrongAlpn, got Ok"),
        };
        wrong(
            guard(c.open_pair(client.hello())).await.map(|_| ()),
            Alpn::Yoink,
            Alpn::Pair,
        );
        wrong(
            guard(s.accept_pair(server.hello())).await.map(|_| ()),
            Alpn::Yoink,
            Alpn::Pair,
        );

        let (client, server, c, s) = pairing_pair().await;
        wrong(
            guard(c.open_control(client.hello())).await.map(|_| ()),
            Alpn::Pair,
            Alpn::Yoink,
        );
        wrong(
            guard(s.accept_control(server.hello())).await.map(|_| ()),
            Alpn::Pair,
            Alpn::Yoink,
        );
        // The input channel is `yoink/1` only too.
        wrong(
            guard(c.open_input(client.hello())).await.map(|_| ()),
            Alpn::Pair,
            Alpn::Yoink,
        );
        wrong(
            guard(s.accept_input(server.hello())).await.map(|_| ()),
            Alpn::Pair,
            Alpn::Yoink,
        );
    }

    #[tokio::test]
    async fn major_version_mismatch_sends_hello_reject_and_closes() {
        let (client, server, c, s) = pinned_pair().await;
        let mut future_hello = client.hello().clone();
        future_hello.version = ProtocolVersion { major: 2, minor: 3 };

        let (opened, accepted) = guard(async {
            tokio::join!(
                c.open_control(&future_hello),
                s.accept_control(server.hello())
            )
        })
        .await;
        let code = WireErrorCode::IncompatibleVersion {
            peer_major: 2,
            supported_major: 1,
        };
        match opened {
            Err(TransportError::Rejected(got)) => assert_eq!(got, code),
            other => panic!("expected Rejected on the v2 side, got {other:?}"),
        }
        match accepted {
            Err(TransportError::Rejected(got)) => assert_eq!(got, code),
            other => panic!("expected Rejected on the v1 side, got {other:?}"),
        }
        guard(c.closed()).await;
        guard(s.closed()).await;
    }

    #[tokio::test]
    async fn hello_identity_must_match_certificate() {
        let other = identity();
        let violation = |r: Result<(), TransportError>| match r {
            Err(TransportError::Rejected(WireErrorCode::ProtocolViolation)) => {}
            other => panic!("expected Rejected(ProtocolViolation), got {other:?}"),
        };

        // The dialer claims another device's id.
        let (client, server, c, s) = pairing_pair().await;
        let mut lie = client.hello().clone();
        lie.device.id = other.device_id();
        let (opened, accepted) =
            guard(async { tokio::join!(c.open_pair(&lie), s.accept_pair(server.hello())) }).await;
        violation(accepted.map(|_| ()));
        violation(opened.map(|_| ()));
        guard(s.closed()).await;

        // The dialer claims another certificate.
        let (client, server, c, s) = pairing_pair().await;
        let mut lie = client.hello().clone();
        lie.device.cert_fp = other.cert_fingerprint();
        let (opened, accepted) =
            guard(async { tokio::join!(c.open_pair(&lie), s.accept_pair(server.hello())) }).await;
        violation(accepted.map(|_| ()));
        violation(opened.map(|_| ()));

        // The acceptor lies; the dialer catches it. The acceptor has
        // already sent its Hello and returned, so it sees the dialer's
        // HelloReject as the first message, then the connection closes.
        let (client, server, c, s) = pinned_pair().await;
        let mut lie = server.hello().clone();
        lie.device.id = DeviceId([0xab; 32]);
        let (opened, accepted) =
            guard(async { tokio::join!(c.open_control(client.hello()), s.accept_control(&lie)) })
                .await;
        violation(opened.map(|_| ()));
        let (_stx, mut srx, _) = accepted.unwrap();
        match guard(srx.recv()).await {
            Ok(Some(ControlMessage::HelloReject { code, .. })) => {
                assert_eq!(code, WireErrorCode::ProtocolViolation);
            }
            other => panic!("expected HelloReject, got {other:?}"),
        }
        guard(c.closed()).await;
        guard(s.closed()).await;
    }

    #[tokio::test]
    async fn oversized_frame_header_rejected_before_reading_body() {
        // In the Hello: a raw stream whose first header claims u32::MAX
        // bytes and never sends a body or finishes.
        let (_client, server, c, s) = pinned_pair().await;
        let (mut send, _recv) = guard(c.conn.open_bi()).await.unwrap();
        guard(send.write_all(&[ControlKind::TAG])).await.unwrap();
        guard(send.write_all(&u32::MAX.to_be_bytes()))
            .await
            .unwrap();
        match guard(s.accept_control(server.hello())).await {
            Err(TransportError::Codec(CodecError::FrameTooLarge(n))) => assert_eq!(n, u32::MAX),
            other => panic!("expected FrameTooLarge, got {other:?}"),
        }

        // After the Hello, on an open control channel.
        let (client, server, c, s) = pinned_pair().await;
        let (opened, accepted) = guard(async {
            tokio::join!(
                c.open_control(client.hello()),
                s.accept_control(server.hello())
            )
        })
        .await;
        let (mut ctx, _crx, _) = opened.unwrap();
        let (_stx, mut srx, _) = accepted.unwrap();
        let too_big = u32::try_from(yoink_proto::MAX_CONTROL_FRAME_BYTES + 1).unwrap();
        guard(ctx.0.writer.send.write_all(&too_big.to_be_bytes()))
            .await
            .unwrap();
        match guard(srx.recv()).await {
            Err(TransportError::Codec(CodecError::FrameTooLarge(n))) => assert_eq!(n, too_big),
            other => panic!("expected FrameTooLarge, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn channel_tag_stops_crossed_streams() {
        // Control and input share ALPN `yoink/1` and byte-identical
        // `Hello` encodings: the channel tag is what keeps an
        // `accept_control` from consuming an input stream (and the
        // reverse) and completing a mismatched `Hello`.
        let (client, server, c, s) = pinned_pair().await;
        let mut input_hello = client.hello().clone();
        input_hello.capabilities = Capabilities::INPUT;
        let (opened, accepted) = guard(async {
            tokio::join!(c.open_input(&input_hello), s.accept_control(server.hello()))
        })
        .await;
        assert!(
            matches!(
                accepted,
                Err(TransportError::UnexpectedMessage("channel tag"))
            ),
            "accept_control must refuse an input stream: {accepted:?}"
        );
        assert!(opened.is_err(), "the dialer's open must fail too");

        let (client, server, c, s) = pinned_pair().await;
        let mut input_hello = server.hello().clone();
        input_hello.capabilities = Capabilities::INPUT;
        let (opened, accepted) = guard(async {
            tokio::join!(c.open_control(client.hello()), s.accept_input(&input_hello))
        })
        .await;
        assert!(
            matches!(
                accepted,
                Err(TransportError::UnexpectedMessage("channel tag"))
            ),
            "accept_input must refuse a control stream: {accepted:?}"
        );
        assert!(opened.is_err(), "the dialer's open must fail too");
    }

    #[tokio::test]
    async fn input_channel_requires_input_capability() {
        let (client, _server, c, _s) = pinned_pair().await;
        // A local Hello without INPUT fails before a stream is touched.
        match c.open_input(client.hello()).await {
            Err(TransportError::MissingCapability(caps)) => {
                assert_eq!(caps, Capabilities::INPUT);
            }
            other => panic!("expected MissingCapability, got {other:?}"),
        }

        // The acceptor's local Hello lacks INPUT: it refuses before
        // accepting a stream. The dialer's open hangs on a stream
        // nobody took — closing the connection unsticks it.
        let (client, server, c, s) = pinned_pair().await;
        let mut client_hello = client.hello().clone();
        client_hello.capabilities = Capabilities::INPUT;
        let open_fut = c.open_input(&client_hello);
        tokio::pin!(open_fut);
        match s.accept_input(server.hello()).await {
            Err(TransportError::MissingCapability(caps)) => {
                assert_eq!(caps, Capabilities::INPUT);
            }
            other => panic!("expected MissingCapability, got {other:?}"),
        }
        s.close(ERR_NORMAL, b"test done");
        assert!(guard(open_fut).await.is_err());

        // The peer's Hello lacks INPUT: the dialer's open completes the
        // Hello exchange, then refuses the channel itself — the
        // connection stays up and the acceptor reads the HelloReject.
        let (client, server, c, s) = pinned_pair().await;
        let mut client_hello = client.hello().clone();
        client_hello.capabilities = Capabilities::INPUT;
        let mut server_hello = server.hello().clone();
        server_hello.capabilities = Capabilities::INPUT;
        // The acceptor completes its half with INPUT but the dialer
        // then checks the peer's (acceptor's) Hello — which we give
        // INPUT only on the local side; instead exercise the dialer's
        // peer check: the server replies with an INPUT-less Hello.
        let mut reply_hello = server.hello().clone();
        reply_hello.capabilities = Capabilities::LAYOUT;
        let (opened, accepted) = guard(async {
            tokio::join!(c.open_input(&client_hello), async {
                // Manual accept: the early local check would refuse a
                // non-INPUT Hello, so accept a raw stream and run the
                // Hello exchange by hand.
                let (send, mut recv) = s.conn.accept_bi().await.unwrap();
                let mut tag = [0u8; 1];
                recv.read_exact(&mut tag).await.unwrap();
                assert_eq!(tag[0], InputKind::TAG);
                let mut rx = TypedReceiver::<InputKind>::new(recv);
                let mut tx = TypedSender::<InputKind>::new(send);
                match rx.recv().await.unwrap() {
                    Some(InputMessage::Hello(_)) => {}
                    other => panic!("expected Hello, got {other:?}"),
                }
                tx.send(&InputKind::hello(reply_hello.clone()))
                    .await
                    .unwrap();
                match rx.recv().await.unwrap() {
                    Some(InputMessage::HelloReject { code, .. }) => code,
                    other => panic!("expected HelloReject, got {other:?}"),
                }
            })
        })
        .await;
        match opened {
            Err(TransportError::MissingCapability(caps)) => {
                assert_eq!(caps, Capabilities::INPUT);
            }
            other => panic!("expected MissingCapability, got {other:?}"),
        }
        assert_eq!(accepted, WireErrorCode::ProtocolViolation);
    }

    #[tokio::test]
    async fn input_frame_bound_enforced_at_the_channel() {
        let (client, server, c, s) = pinned_pair().await;
        let mut client_hello = client.hello().clone();
        client_hello.capabilities = Capabilities::INPUT;
        let mut server_hello = server.hello().clone();
        server_hello.capabilities = Capabilities::INPUT;
        let (opened, accepted) = guard(async {
            tokio::join!(c.open_input(&client_hello), s.accept_input(&server_hello))
        })
        .await;
        let (mut ctx, _crx, _) = opened.unwrap();
        let (_stx, mut srx, _) = accepted.unwrap();

        // One byte over the input bound is refused at the header.
        let too_big = u32::try_from(yoink_proto::MAX_INPUT_FRAME_BYTES + 1).unwrap();
        guard(ctx.0.writer.send.write_all(&too_big.to_be_bytes()))
            .await
            .unwrap();
        match guard(srx.recv()).await {
            Err(TransportError::Codec(CodecError::FrameTooLarge(n))) => assert_eq!(n, too_big),
            other => panic!("expected FrameTooLarge, got {other:?}"),
        }

        // Exactly at the bound passes the header check (and then fails
        // decode — the bound itself does not reject it).
        let (client, server, c, s) = pinned_pair().await;
        let mut client_hello = client.hello().clone();
        client_hello.capabilities = Capabilities::INPUT;
        let mut server_hello = server.hello().clone();
        server_hello.capabilities = Capabilities::INPUT;
        let (opened, accepted) = guard(async {
            tokio::join!(c.open_input(&client_hello), s.accept_input(&server_hello))
        })
        .await;
        let (mut ctx, _crx, _) = opened.unwrap();
        let (_stx, mut srx, _) = accepted.unwrap();
        let at_bound = u32::try_from(yoink_proto::MAX_INPUT_FRAME_BYTES).unwrap();
        guard(ctx.0.writer.send.write_all(&at_bound.to_be_bytes()))
            .await
            .unwrap();
        guard(
            ctx.0
                .writer
                .send
                .write_all(&vec![0u8; yoink_proto::MAX_INPUT_FRAME_BYTES]),
        )
        .await
        .unwrap();
        match guard(srx.recv()).await {
            Err(TransportError::Codec(CodecError::Decode)) => {}
            other => panic!("expected Decode (bound accepted), got {other:?}"),
        }

        // A frame larger than 1 KiB is still legal on the control
        // channel — the tighter bound is input-only.
        let (client, server, c, s) = pinned_pair().await;
        let (opened, accepted) = guard(async {
            tokio::join!(
                c.open_control(client.hello()),
                s.accept_control(server.hello())
            )
        })
        .await;
        let (mut ctx, _crx, _) = opened.unwrap();
        let (_stx, mut srx, _) = accepted.unwrap();
        let over_input = u32::try_from(yoink_proto::MAX_INPUT_FRAME_BYTES + 1).unwrap();
        guard(ctx.0.writer.send.write_all(&over_input.to_be_bytes()))
            .await
            .unwrap();
        guard(
            ctx.0
                .writer
                .send
                .write_all(&vec![0u8; yoink_proto::MAX_INPUT_FRAME_BYTES + 1]),
        )
        .await
        .unwrap();
        match guard(srx.recv()).await {
            Err(TransportError::Codec(CodecError::Decode)) => {}
            other => panic!("expected Decode (control bound is larger), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn pinset_replace_all_takes_effect_for_new_connections() {
        let client = Node::new();
        let server = Node::new();
        client.pins.insert(server.fp());

        // Not pinned on the server yet.
        let (_, accepted) = connect(&client, &server, Alpn::Yoink, None).await;
        assert!(matches!(accepted, Err(TransportError::UnpinnedPeer(_))));

        // Pinned after replace_all.
        server.pins.replace_all([client.fp()]);
        assert!(server.pins.contains(&client.fp()));
        let (dialed, accepted) = connect(&client, &server, Alpn::Yoink, None).await;
        assert!(dialed.is_ok());
        assert!(accepted.is_ok());

        // Replacing with a set that leaves the client out refuses it again.
        server.pins.replace_all([server.fp()]);
        assert!(!server.pins.contains(&client.fp()));
        let (_, accepted) = connect(&client, &server, Alpn::Yoink, None).await;
        assert!(matches!(accepted, Err(TransportError::UnpinnedPeer(_))));

        // The client side reads the same shared set.
        server.pins.replace_all([client.fp()]);
        client.pins.replace_all(std::iter::empty());
        let (dialed, accepted) = connect(&client, &server, Alpn::Yoink, None).await;
        assert!(dialed.is_err());
        assert!(accepted.is_err());
    }

    #[tokio::test]
    async fn datagram_stub_roundtrips_small_payload() {
        let (_client, _server, c, s) = pinned_pair().await;
        c.send_datagram(b"ping").unwrap();
        assert_eq!(guard(s.read_datagram()).await.unwrap(), b"ping".to_vec());
        s.send_datagram(b"pong").unwrap();
        assert_eq!(guard(c.read_datagram()).await.unwrap(), b"pong".to_vec());

        let too_big = vec![0u8; MAX_DATAGRAM_BYTES + 1];
        assert!(c.send_datagram(&too_big).is_err());
    }

    #[test]
    fn connection_error_text_never_includes_peer_reason_bytes() {
        let base = quinn::ConnectionError::TransportError(
            quinn::TransportErrorCode::PROTOCOL_VIOLATION.into(),
        );
        let quinn::ConnectionError::TransportError(mut inner) = base else {
            panic!("constructed a TransportError variant");
        };
        inner.reason = "PEER-CONTROLLED-TEXT".into();
        let text =
            TransportError::Connection(quinn::ConnectionError::TransportError(inner)).to_string();
        assert!(!text.contains("PEER-CONTROLLED-TEXT"), "{text}");
        assert!(text.contains("protocol compliance"), "{text}");
    }
}
