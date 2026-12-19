//! Pairing core (spec 3.6): the host's 6-digit code with its rotation and
//! lockout policy, and the SPAKE2 + key-confirmation protocol. Sans-IO:
//! callers feed received [`PairMessage`]s in and send what comes out.
//!
//! The joiner is SPAKE2 side A, the host side B. After the transport's
//! `Hello` exchange:
//!
//! 1. joiner → host: `SpakeMsg { msg_a }`
//! 2. host: takes one attempt from [`HostPairingGate`] (refused with
//!    `Outcome(LockedOut)` during a lockout), runs SPAKE2 with that code and
//!    replies `SpakeMsg { msg_b }`
//! 3. joiner → host: `KeyConfirm { mac_joiner }`
//! 4. host: checks `mac_joiner` in constant time. Mismatch:
//!    `Outcome(InvalidCode)`. Match: `KeyConfirm { mac_host }`, then
//!    `Outcome(Paired)`.
//! 5. joiner: checks `mac_host` in constant time, then expects `Paired`.
//!
//! The joiner proves knowledge of the code first, so a guesser learns
//! nothing beyond "wrong code" and gets exactly one guess per attempt.
//!
//! Construction (all byte strings concatenated, fingerprints 32 bytes, the
//! SPAKE2 messages 33 bytes including the side byte, so the encoding is
//! unambiguous):
//!
//! - password: the 6 ASCII digits of the code
//! - `id_a = "yoink-pair/1 joiner " || joiner_fp`
//! - `id_b = "yoink-pair/1 host " || host_fp`
//! - `transcript = "yoink-pair/1 transcript" || joiner_fp || host_fp || msg_a || msg_b`
//! - `k = SPAKE2-Ed25519 shared key` (spake2 0.4 already hashes the
//!   password, both identities, both messages and the shared point into it)
//! - `k_joiner = HMAC-SHA256(k, "yoink-pair/1 confirm joiner")`,
//!   `k_host = HMAC-SHA256(k, "yoink-pair/1 confirm host")`
//! - `mac_joiner = HMAC-SHA256(k_joiner, transcript)`,
//!   `mac_host = HMAC-SHA256(k_host, transcript)`
//!
//! Each side uses the certificate fingerprints it sees on its own TLS
//! connection, so a relay that terminates TLS with its own certificate
//! makes the two sides derive different keys and the MAC check fails.
//! Distinct labels make the two MACs differ, so a reflected MAC fails.
//!
//! Secrets (code, SPAKE2 key, confirmation keys) never appear in `Debug`,
//! errors or logs (invariant I6) and are overwritten with zeros when
//! dropped, best effort: copies held inside `spake2` (its `Password` and
//! state) and `ring` (`hmac::Key`) cannot be wiped from here.

use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rand::TryRngCore;
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use yoink_platform::Clock;
use yoink_proto::{CertFingerprint, PairMessage, PairOutcome};

use crate::endpoint::{PairReceiver, PairSender, TransportError};

/// How long a pairing code stays valid before it is replaced.
pub const PAIRING_CODE_TTL_MS: u64 = 5 * 60 * 1_000;
/// Longest time the whole exchange after the `Hello` may take, on either
/// side. The joiner sends right after the user typed the code, so an
/// honest exchange is a few round trips (milliseconds on a LAN); 30 s
/// leaves room for a slow network while a silent peer cannot hold a host
/// attempt (and the used-up code) open indefinitely.
pub const PAIRING_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(30);
/// Consecutive failed guesses that start a lockout. Only a joiner key
/// confirmation that fails to verify (or another message in its place)
/// counts: nothing derived from the key reaches the joiner before that,
/// so earlier failures test no guess.
pub const PAIRING_MAX_FAILURES: u32 = 5;
/// How long a lockout lasts.
pub const PAIRING_LOCKOUT_MS: u64 = 60_000;

/// Digits in a pairing code.
const CODE_DIGITS: usize = 6;
/// Number of distinct codes.
const CODE_MODULUS: u32 = 1_000_000;
/// The largest multiple of [`CODE_MODULUS`] that fits in a `u32`. Draws at
/// or above it are rejected so every code is equally likely.
const CODE_REJECT_FROM: u32 = 4_294_000_000;
/// Length of an Ed25519 SPAKE2 message: side byte + compressed point.
const SPAKE_MSG_LEN: usize = 33;
/// Length of an HMAC-SHA256 output.
const MAC_LEN: usize = 32;
/// SPAKE2 identity prefix of the joiner (side A).
const JOINER_ID_PREFIX: &[u8] = b"yoink-pair/1 joiner ";
/// SPAKE2 identity prefix of the host (side B).
const HOST_ID_PREFIX: &[u8] = b"yoink-pair/1 host ";
/// Domain separation tag at the start of the confirmation transcript.
const TRANSCRIPT_TAG: &[u8] = b"yoink-pair/1 transcript";
/// Label deriving the joiner's confirmation key.
const JOINER_CONFIRM_LABEL: &[u8] = b"yoink-pair/1 confirm joiner";
/// Label deriving the host's confirmation key.
const HOST_CONFIRM_LABEL: &[u8] = b"yoink-pair/1 confirm host";
/// Failed draws from `ring`'s OS source before trying `rand`'s `OsRng`.
const RING_RNG_ATTEMPTS: u32 = 16;
/// Most draws (failed or rejected) for one code before giving up with
/// [`PairingError::RandomUnavailable`]. A working source needs more than
/// one draw with probability 0.02 %, so 64 is never reached by chance.
const MAX_CODE_DRAWS: u32 = 64;
/// Most fresh codes [`HostPairingGate::rotate`] draws looking for one that
/// differs from the old code (a repeat has probability 1e-6 per draw).
const MAX_ROTATE_DRAWS: u32 = 8;

/// Why pairing failed. Messages never contain the code, keys or peer
/// bytes (invariant I6).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PairingError {
    /// The typed code is not 6 digits.
    #[error("pairing code must be 6 ASCII digits")]
    MalformedCode,
    /// The code was wrong or had expired.
    #[error("invalid or expired pairing code")]
    InvalidCode,
    /// Too many wrong codes; the host refuses attempts for a while.
    #[error("too many wrong pairing codes; try again in {retry_after_secs} s")]
    LockedOut {
        /// Seconds until the host accepts attempts again.
        retry_after_secs: u32,
    },
    /// The host's key confirmation did not match: wrong code or a
    /// machine in the middle.
    #[error("key confirmation MAC mismatch (wrong code or MITM)")]
    ConfirmationFailed,
    /// The peer sent a message that is not valid in the current state.
    #[error("unexpected pairing message for the current state")]
    UnexpectedMessage,
    /// The peer's SPAKE2 message was malformed.
    #[error("malformed key exchange message from the peer")]
    Crypto,
    /// No code could be drawn because the OS random source failed.
    #[error("the OS random source is unavailable")]
    RandomUnavailable,
    /// The pairing channel failed or closed early. Holds the
    /// [`TransportError`]'s text (a `String` because `TransportError` is not
    /// `PartialEq`), which never contains peer bytes.
    #[error("transport error: {0}")]
    Transport(String),
    /// The exchange did not finish within [`PAIRING_EXCHANGE_TIMEOUT`].
    #[error("pairing timed out")]
    TimedOut,
}

impl From<TransportError> for PairingError {
    fn from(err: TransportError) -> Self {
        Self::Transport(err.to_string())
    }
}

/// Compares two byte strings in constant time for equal lengths. `ring`'s
/// own helper (`ring::constant_time::verify_slices_are_equal`) is
/// deprecated and hidden in ring 0.17, so this folds XORs instead.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a
        .iter()
        .zip(b)
        .fold(0u8, |acc, (x, y)| acc | std::hint::black_box(x ^ y));
    std::hint::black_box(diff) == 0
}

/// Overwrites a buffer with zeros. Best effort: `black_box` discourages
/// the compiler from removing the store as dead.
fn wipe(buf: &mut [u8]) {
    buf.fill(0);
    std::hint::black_box(buf);
}

/// A 6-digit pairing code, stored as ASCII digits. `Debug` is redacted and
/// there is no `Display`: use [`PairingCode::expose_display`] only where the
/// code must be shown.
/// Equality is constant time.
#[derive(Clone, Eq)]
pub struct PairingCode([u8; CODE_DIGITS]);

impl PartialEq for PairingCode {
    fn eq(&self, other: &Self) -> bool {
        ct_eq(&self.0, &other.0)
    }
}

impl PairingCode {
    /// Draws a uniformly random code from the OS random source.
    ///
    /// Draws `u32`s from `ring::rand::SystemRandom` and rejects values at
    /// or above 4 294 000 000 so `n % 1_000_000` is unbiased. A failed draw
    /// is retried; after 16 failures it switches to `rand`'s `OsRng` (the
    /// same OS source through a different binding). After 64 draws in
    /// total without a code it returns
    /// [`PairingError::RandomUnavailable`]; it never panics.
    pub fn generate_os_random() -> Result<Self, PairingError> {
        let ring_rng = SystemRandom::new();
        let mut ring_failures = 0u32;
        Self::generate_from(|| {
            if ring_failures < RING_RNG_ATTEMPTS {
                let mut buf = [0u8; 4];
                let draw = ring_rng
                    .fill(&mut buf)
                    .ok()
                    .map(|()| u32::from_le_bytes(buf));
                wipe(&mut buf);
                if draw.is_none() {
                    ring_failures += 1;
                }
                draw
            } else {
                rand::rngs::OsRng.try_next_u32().ok()
            }
        })
    }

    /// Draws from `draw` (`None` = the source failed) until a value passes
    /// [`code_from_u32`], at most [`MAX_CODE_DRAWS`] times.
    fn generate_from(mut draw: impl FnMut() -> Option<u32>) -> Result<Self, PairingError> {
        for _ in 0..MAX_CODE_DRAWS {
            if let Some(code) = draw().and_then(code_from_u32) {
                return Ok(code);
            }
        }
        tracing::error!("pairing code generation failed: OS random source unavailable");
        Err(PairingError::RandomUnavailable)
    }

    /// Parses a code typed by the user. ASCII spaces and `-` are ignored
    /// (`"123 456"`, `"123-456"`); anything else that is not an ASCII digit,
    /// or a digit count other than 6, is [`PairingError::MalformedCode`].
    pub fn parse(input: &str) -> Result<Self, PairingError> {
        let mut digits = [0u8; CODE_DIGITS];
        let mut len = 0usize;
        for byte in input.bytes() {
            match byte {
                b' ' | b'-' => {}
                b'0'..=b'9' => {
                    let slot = digits.get_mut(len).ok_or(PairingError::MalformedCode)?;
                    *slot = byte;
                    len += 1;
                }
                _ => return Err(PairingError::MalformedCode),
            }
        }
        if len == CODE_DIGITS {
            Ok(Self(digits))
        } else {
            Err(PairingError::MalformedCode)
        }
    }

    /// The code as 6 digits, e.g. `"042917"`. Only for the host's pairing
    /// view, where the user reads it off the screen. Never log it or put it
    /// in an error (invariant I6).
    pub fn expose_display(&self) -> &str {
        // Always 6 ASCII digits by construction.
        std::str::from_utf8(&self.0).unwrap_or("")
    }
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingCode(<redacted>)")
    }
}

impl Drop for PairingCode {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// Maps one random `u32` to a code, or `None` if it falls in the biased
/// tail (`value >= 4_294_000_000`). Every code has exactly 4294 accepted
/// preimages.
fn code_from_u32(value: u32) -> Option<PairingCode> {
    if value >= CODE_REJECT_FROM {
        return None;
    }
    let mut rest = value % CODE_MODULUS;
    let mut digits = [b'0'; CODE_DIGITS];
    for slot in digits.iter_mut().rev() {
        // `rest % 10` is below 10, so the cast is lossless.
        *slot = b'0' + (rest % 10) as u8;
        rest /= 10;
    }
    Some(PairingCode(digits))
}

/// The host's code and attempt policy: a code lives at most
/// [`PAIRING_CODE_TTL_MS`] and is replaced after every attempt;
/// [`PAIRING_MAX_FAILURES`] consecutive failures lock pairing for
/// [`PAIRING_LOCKOUT_MS`].
///
/// If the OS random source fails, the gate never falls back to an old
/// code: an expired code is not shown or accepted, and
/// [`HostPairingGate::begin_attempt`] hands a code to an attempt only once
/// its replacement has been drawn, so a code used in an attempt can never
/// be accepted again.
pub struct HostPairingGate {
    /// Time source.
    clock: Arc<dyn Clock>,
    /// Draws new codes; [`PairingCode::generate_os_random`] outside tests.
    code_source: fn() -> Result<PairingCode, PairingError>,
    /// The code currently shown.
    code: PairingCode,
    /// When `code` was drawn, in `Clock::now_ms` time.
    issued_at_ms: u64,
    /// Failed attempts since the last success or lockout.
    consecutive_failures: u32,
    /// End of the current or last lockout.
    locked_until_ms: Option<u64>,
}

impl HostPairingGate {
    /// Creates a gate with a fresh code. Fails only if the OS random
    /// source is unavailable.
    pub fn new(clock: Arc<dyn Clock>) -> Result<Self, PairingError> {
        Self::with_code_source(clock, PairingCode::generate_os_random)
    }

    /// [`HostPairingGate::new`] with the code source injected.
    fn with_code_source(
        clock: Arc<dyn Clock>,
        code_source: fn() -> Result<PairingCode, PairingError>,
    ) -> Result<Self, PairingError> {
        let code = code_source()?;
        let issued_at_ms = clock.now_ms();
        Ok(Self {
            clock,
            code_source,
            code,
            issued_at_ms,
            consecutive_failures: 0,
            locked_until_ms: None,
        })
    }

    /// The code to show, replaced first if it is
    /// [`PAIRING_CODE_TTL_MS`] old or older. If it has expired and no new
    /// code can be drawn, returns [`PairingError::RandomUnavailable`]
    /// rather than the expired code.
    pub fn active_code(&mut self) -> Result<&PairingCode, PairingError> {
        let age_ms = self.clock.now_ms().saturating_sub(self.issued_at_ms);
        if age_ms >= PAIRING_CODE_TTL_MS {
            self.rotate()?;
        }
        Ok(&self.code)
    }

    /// Replaces the code with a fresh one, always different from the old.
    /// On [`PairingError::RandomUnavailable`] the current code is kept; it
    /// has not been used in an attempt (see [`HostPairingGate`]).
    pub fn rotate(&mut self) -> Result<&PairingCode, PairingError> {
        let next = self.draw_replacement()?;
        self.code = next;
        self.issued_at_ms = self.clock.now_ms();
        Ok(&self.code)
    }

    /// Draws a code that differs from the current one.
    fn draw_replacement(&self) -> Result<PairingCode, PairingError> {
        for _ in 0..MAX_ROTATE_DRAWS {
            let next = (self.code_source)()?;
            if next != self.code {
                return Ok(next);
            }
        }
        Err(PairingError::RandomUnavailable)
    }

    /// Failed attempts since the last success or lockout, for the UI.
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// Whole seconds left in the current lockout, rounded up, or `None`
    /// when attempts are allowed.
    pub fn is_locked_out(&self) -> Option<u32> {
        let until = self.locked_until_ms?;
        let now = self.clock.now_ms();
        if now >= until {
            return None;
        }
        let secs = (until - now).div_ceil(1_000);
        Some(u32::try_from(secs).unwrap_or(u32::MAX))
    }

    /// Starts one attempt and returns the current, unexpired code, which
    /// is replaced at the same moment so the next attempt needs the new
    /// code. Report a wrong code with [`HostPairingGate::record_outcome`];
    /// an attempt that never reaches key confirmation records nothing.
    ///
    /// Errors: [`PairingError::LockedOut`] during a lockout, and
    /// [`PairingError::RandomUnavailable`] if the expired code or the
    /// replacement cannot be drawn. In both cases no code is used and no
    /// failure is counted.
    pub fn begin_attempt(&mut self) -> Result<PairingCode, PairingError> {
        if let Some(retry_after_secs) = self.is_locked_out() {
            return Err(PairingError::LockedOut { retry_after_secs });
        }
        self.active_code()?;
        let next = self.draw_replacement()?;
        let spent = std::mem::replace(&mut self.code, next);
        self.issued_at_ms = self.clock.now_ms();
        Ok(spent)
    }

    /// Records the result of an attempt started with
    /// [`HostPairingGate::begin_attempt`]. A success resets the failure
    /// streak; the [`PAIRING_MAX_FAILURES`]th consecutive failure starts a
    /// lockout and resets the streak.
    pub fn record_outcome(&mut self, succeeded: bool) {
        if succeeded {
            self.consecutive_failures = 0;
            return;
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        tracing::debug!(
            consecutive_failures = self.consecutive_failures,
            "pairing attempt failed"
        );
        if self.consecutive_failures >= PAIRING_MAX_FAILURES {
            self.consecutive_failures = 0;
            self.locked_until_ms = Some(self.clock.now_ms().saturating_add(PAIRING_LOCKOUT_MS));
            tracing::warn!(
                lockout_secs = PAIRING_LOCKOUT_MS / 1_000,
                "pairing locked after repeated failed attempts"
            );
        }
    }

    /// Sets the code, for tests that need a known code twice.
    #[cfg(test)]
    fn set_code_for_test(&mut self, code: PairingCode) {
        self.code = code;
        self.issued_at_ms = self.clock.now_ms();
    }
}

impl fmt::Debug for HostPairingGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostPairingGate")
            .field("code", &format_args!("<redacted>"))
            .field("issued_at_ms", &self.issued_at_ms)
            .field("consecutive_failures", &self.consecutive_failures)
            .field("locked_until_ms", &self.locked_until_ms)
            .finish_non_exhaustive()
    }
}

/// What to do after feeding a message in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairStep {
    /// Send these messages (possibly none) and wait for the next one.
    Send(Vec<PairMessage>),
    /// Send these messages (possibly none); pairing succeeded.
    Done(Vec<PairMessage>),
}

/// 32 secret bytes, zeroed on drop. No `Debug`.
struct Secret32([u8; MAC_LEN]);

impl Drop for Secret32 {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// A SPAKE2 identity: `prefix || fingerprint`.
fn identity(prefix: &[u8], fingerprint: &CertFingerprint) -> Identity {
    let mut bytes = Vec::with_capacity(prefix.len() + fingerprint.0.len());
    bytes.extend_from_slice(prefix);
    bytes.extend_from_slice(&fingerprint.0);
    Identity::new(&bytes)
}

/// The confirmation transcript. Every part after the tag has a fixed
/// length, so the concatenation is unambiguous.
fn transcript(
    joiner_fp: &CertFingerprint,
    host_fp: &CertFingerprint,
    msg_a: &[u8; SPAKE_MSG_LEN],
    msg_b: &[u8; SPAKE_MSG_LEN],
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(TRANSCRIPT_TAG.len() + 2 * 32 + 2 * SPAKE_MSG_LEN);
    bytes.extend_from_slice(TRANSCRIPT_TAG);
    bytes.extend_from_slice(&joiner_fp.0);
    bytes.extend_from_slice(&host_fp.0);
    bytes.extend_from_slice(msg_a);
    bytes.extend_from_slice(msg_b);
    bytes
}

/// Copies a SPAKE2 message into the fixed wire array. Ed25519 messages
/// are always 33 bytes; a wrong length would only make the peer's
/// `finish` fail.
fn spake_payload(msg: &[u8]) -> [u8; SPAKE_MSG_LEN] {
    debug_assert_eq!(msg.len(), SPAKE_MSG_LEN);
    let mut payload = [0u8; SPAKE_MSG_LEN];
    for (dst, src) in payload.iter_mut().zip(msg) {
        *dst = *src;
    }
    payload
}

/// Copies an HMAC-SHA256 tag out, so it can be wiped later.
fn tag_bytes(tag: &hmac::Tag) -> [u8; MAC_LEN] {
    let mut out = [0u8; MAC_LEN];
    for (dst, src) in out.iter_mut().zip(tag.as_ref()) {
        *dst = *src;
    }
    out
}

/// Derives `(k_joiner, k_host)` from the SPAKE2 key and wipes it.
fn derive_confirm_keys(mut spake_key: Vec<u8>) -> (Secret32, Secret32) {
    let key = hmac::Key::new(hmac::HMAC_SHA256, &spake_key);
    wipe(&mut spake_key);
    let joiner = Secret32(tag_bytes(&hmac::sign(&key, JOINER_CONFIRM_LABEL)));
    let host = Secret32(tag_bytes(&hmac::sign(&key, HOST_CONFIRM_LABEL)));
    (joiner, host)
}

/// `HMAC-SHA256(key, transcript)`.
fn confirmation_mac(key: &Secret32, transcript: &[u8]) -> [u8; MAC_LEN] {
    let key = hmac::Key::new(hmac::HMAC_SHA256, &key.0);
    tag_bytes(&hmac::sign(&key, transcript))
}

/// Checks a confirmation MAC in constant time.
fn verify_mac(key: &Secret32, transcript: &[u8], mac: &[u8; MAC_LEN]) -> bool {
    let key = hmac::Key::new(hmac::HMAC_SHA256, &key.0);
    hmac::verify(&key, transcript, mac).is_ok()
}

/// The joiner's protocol state.
enum JoinerState {
    /// Sent `msg_a`; waiting for the host's SPAKE2 message.
    AwaitingSpake {
        /// SPAKE2 side A.
        spake: Spake2<Ed25519Group>,
        /// The message sent.
        msg_a: [u8; SPAKE_MSG_LEN],
    },
    /// Sent the joiner MAC; waiting for the host's MAC.
    AwaitingHostConfirm {
        /// The key the host's MAC must verify under.
        host_key: Secret32,
        /// The transcript both MACs cover.
        transcript: Vec<u8>,
    },
    /// The host's MAC verified; waiting for `Outcome(Paired)`.
    AwaitingOutcome,
    /// Paired or failed; nothing more is accepted.
    Finished,
}

impl JoinerState {
    /// A name for `Debug`.
    fn name(&self) -> &'static str {
        match self {
            Self::AwaitingSpake { .. } => "AwaitingSpake",
            Self::AwaitingHostConfirm { .. } => "AwaitingHostConfirm",
            Self::AwaitingOutcome => "AwaitingOutcome",
            Self::Finished => "Finished",
        }
    }
}

/// The joining side of a pairing session (SPAKE2 side A). Any error ends
/// the session; later messages get [`PairingError::UnexpectedMessage`].
pub struct JoinerPairing {
    /// This device's certificate fingerprint.
    joiner_fp: CertFingerprint,
    /// The host's certificate fingerprint as seen on this connection.
    host_fp: CertFingerprint,
    /// Where the protocol is.
    state: JoinerState,
}

impl JoinerPairing {
    /// Starts pairing with the code the user typed. `joiner_fp` is this
    /// device's certificate fingerprint and `host_fp` the one the host
    /// presented on this connection. Send the returned message first.
    pub fn start(
        code: &PairingCode,
        joiner_fp: &CertFingerprint,
        host_fp: &CertFingerprint,
    ) -> (Self, PairMessage) {
        let (spake, msg) = Spake2::<Ed25519Group>::start_a(
            &Password::new(code.0),
            &identity(JOINER_ID_PREFIX, joiner_fp),
            &identity(HOST_ID_PREFIX, host_fp),
        );
        let msg_a = spake_payload(&msg);
        let pairing = Self {
            joiner_fp: *joiner_fp,
            host_fp: *host_fp,
            state: JoinerState::AwaitingSpake { spake, msg_a },
        };
        (pairing, PairMessage::SpakeMsg { payload: msg_a })
    }

    /// Feeds in a message from the host. `Ok(Done)` means paired: the
    /// host proved knowledge of the code and sent `Outcome(Paired)`. A
    /// `LockedOut` or `InvalidCode` outcome may arrive in place of any
    /// expected message.
    pub fn on_message(&mut self, msg: PairMessage) -> Result<PairStep, PairingError> {
        let state = std::mem::replace(&mut self.state, JoinerState::Finished);
        if matches!(state, JoinerState::Finished) {
            return Err(PairingError::UnexpectedMessage);
        }
        match (state, msg) {
            (_, PairMessage::Outcome(PairOutcome::InvalidCode | PairOutcome::Expired)) => {
                Err(PairingError::InvalidCode)
            }
            (_, PairMessage::Outcome(PairOutcome::LockedOut { retry_after_secs })) => {
                Err(PairingError::LockedOut { retry_after_secs })
            }
            (JoinerState::AwaitingSpake { spake, msg_a }, PairMessage::SpakeMsg { payload }) => {
                let spake_key = spake.finish(&payload).map_err(|_| PairingError::Crypto)?;
                let (joiner_key, host_key) = derive_confirm_keys(spake_key);
                let transcript = transcript(&self.joiner_fp, &self.host_fp, &msg_a, &payload);
                let mac = confirmation_mac(&joiner_key, &transcript);
                self.state = JoinerState::AwaitingHostConfirm {
                    host_key,
                    transcript,
                };
                Ok(PairStep::Send(vec![PairMessage::KeyConfirm { mac }]))
            }
            (
                JoinerState::AwaitingHostConfirm {
                    host_key,
                    transcript,
                },
                PairMessage::KeyConfirm { mac },
            ) => {
                if verify_mac(&host_key, &transcript, &mac) {
                    self.state = JoinerState::AwaitingOutcome;
                    Ok(PairStep::Send(Vec::new()))
                } else {
                    Err(PairingError::ConfirmationFailed)
                }
            }
            (JoinerState::AwaitingOutcome, PairMessage::Outcome(PairOutcome::Paired)) => {
                Ok(PairStep::Done(Vec::new()))
            }
            _ => Err(PairingError::UnexpectedMessage),
        }
    }
}

impl fmt::Debug for JoinerPairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinerPairing")
            .field("state", &format_args!("{}", self.state.name()))
            .finish_non_exhaustive()
    }
}

/// The host's protocol state.
enum HostState {
    /// Sent `msg_b`; waiting for the joiner's MAC. The attempt's outcome
    /// is not recorded yet.
    AwaitingJoinerConfirm {
        /// The key the joiner's MAC must verify under.
        joiner_key: Secret32,
        /// The key for the host's own MAC.
        host_key: Secret32,
        /// The transcript both MACs cover.
        transcript: Vec<u8>,
    },
    /// Paired or failed, outcome recorded; nothing more is accepted.
    Finished,
}

/// The host side of a pairing session (SPAKE2 side B). The session
/// records its own outcome in the [`HostPairingGate`]. If the connection
/// ends before the session finishes, call [`HostPairing::abandon`]; the
/// used-up code stays spent, but no failure is counted.
pub struct HostPairing {
    /// Where the protocol is.
    state: HostState,
}

impl HostPairing {
    /// Handles the joiner's first message, which must be its `SpakeMsg`.
    /// Takes one attempt from `gate`; during a lockout the error comes with
    /// an `Outcome(LockedOut)` to send; if the OS random source fails
    /// ([`PairingError::RandomUnavailable`]) nothing is sent. `host_fp` is this device's
    /// certificate fingerprint and `joiner_fp` the one the joiner presented
    /// on this connection. A malformed SPAKE2 message uses up the code but
    /// does not count as a failure: no guess was tested, and counting it
    /// would let any peer lock pairing with junk. On error, send the
    /// returned messages (possibly none) and close.
    pub fn on_first_message(
        gate: &mut HostPairingGate,
        host_fp: &CertFingerprint,
        joiner_fp: &CertFingerprint,
        msg: PairMessage,
    ) -> Result<(Self, Vec<PairMessage>), (PairingError, Vec<PairMessage>)> {
        let PairMessage::SpakeMsg { payload: msg_a } = msg else {
            return Err((PairingError::UnexpectedMessage, Vec::new()));
        };
        let code = match gate.begin_attempt() {
            Ok(code) => code,
            Err(PairingError::LockedOut { retry_after_secs }) => {
                return Err((
                    PairingError::LockedOut { retry_after_secs },
                    vec![PairMessage::Outcome(PairOutcome::LockedOut {
                        retry_after_secs,
                    })],
                ));
            }
            // No code was used: abort without an outcome rather than tell
            // the user their code was wrong.
            Err(err) => return Err((err, Vec::new())),
        };
        let (spake, msg) = Spake2::<Ed25519Group>::start_b(
            &Password::new(code.0),
            &identity(JOINER_ID_PREFIX, joiner_fp),
            &identity(HOST_ID_PREFIX, host_fp),
        );
        drop(code);
        let msg_b = spake_payload(&msg);
        let Ok(spake_key) = spake.finish(&msg_a) else {
            // The code is used up, but no guess was tested: not counted.
            return Err((PairingError::Crypto, Vec::new()));
        };
        let (joiner_key, host_key) = derive_confirm_keys(spake_key);
        let transcript = transcript(joiner_fp, host_fp, &msg_a, &msg_b);
        let pairing = Self {
            state: HostState::AwaitingJoinerConfirm {
                joiner_key,
                host_key,
                transcript,
            },
        };
        Ok((pairing, vec![PairMessage::SpakeMsg { payload: msg_b }]))
    }

    /// Handles the joiner's next message, which must be its `KeyConfirm`.
    /// On success returns `Done` with the host MAC and `Outcome(Paired)` to
    /// send. A wrong MAC is reported as [`PairingError::InvalidCode`] with
    /// `Outcome(InvalidCode)` to send; the host's own MAC is never sent
    /// then. On error, send the returned messages (possibly none) and
    /// close.
    pub fn on_message(
        &mut self,
        gate: &mut HostPairingGate,
        msg: PairMessage,
    ) -> Result<PairStep, (PairingError, Vec<PairMessage>)> {
        let state = std::mem::replace(&mut self.state, HostState::Finished);
        match (state, msg) {
            (
                HostState::AwaitingJoinerConfirm {
                    joiner_key,
                    host_key,
                    transcript,
                },
                PairMessage::KeyConfirm { mac },
            ) => {
                if verify_mac(&joiner_key, &transcript, &mac) {
                    gate.record_outcome(true);
                    let mac = confirmation_mac(&host_key, &transcript);
                    Ok(PairStep::Done(vec![
                        PairMessage::KeyConfirm { mac },
                        PairMessage::Outcome(PairOutcome::Paired),
                    ]))
                } else {
                    gate.record_outcome(false);
                    Err((
                        PairingError::InvalidCode,
                        vec![PairMessage::Outcome(PairOutcome::InvalidCode)],
                    ))
                }
            }
            (HostState::AwaitingJoinerConfirm { .. }, _) => {
                gate.record_outcome(false);
                Err((PairingError::UnexpectedMessage, Vec::new()))
            }
            (HostState::Finished, _) => Err((PairingError::UnexpectedMessage, Vec::new())),
        }
    }

    /// Ends a session the connection dropped. Records nothing: the code is
    /// already spent, and a joiner that leaves before sending its key
    /// confirmation has seen nothing derived from the key, so it tested no
    /// guess and cannot test one offline. Counting it would let any peer
    /// lock pairing by connecting and disconnecting.
    pub fn abandon(self, _gate: &mut HostPairingGate) {}
}

impl fmt::Debug for HostPairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match self.state {
            HostState::AwaitingJoinerConfirm { .. } => "AwaitingJoinerConfirm",
            HostState::Finished => "Finished",
        };
        f.debug_struct("HostPairing")
            .field("state", &format_args!("{state}"))
            .finish()
    }
}

/// Runs the joiner's side of pairing on an open `yoink-pair/1` channel.
///
/// The caller must already have run [`PeerConnection::open_pair`], so the
/// `Hello`s are exchanged and checked. `joiner_fp` is this device's
/// certificate fingerprint and `host_fp` the connection's
/// [`PeerConnection::peer_fp`]: the fingerprint the TLS handshake proved,
/// never one taken from a message.
///
/// `Ok` means the host proved it knows `code` over this very TLS
/// connection; the caller then stores the host in the trust store. The
/// whole exchange is bounded by [`PAIRING_EXCHANGE_TIMEOUT`]
/// ([`PairingError::TimedOut`]). The stream is finished on every exit;
/// keep the connection open a moment afterwards (or until the peer closes)
/// so the last messages are delivered, because closing a QUIC connection
/// discards unsent stream data.
///
/// Never log `code` or anything derived from it (invariant I6).
///
/// [`PeerConnection::open_pair`]: crate::endpoint::PeerConnection::open_pair
/// [`PeerConnection::peer_fp`]: crate::endpoint::PeerConnection::peer_fp
pub async fn run_joiner_pairing(
    tx: &mut PairSender,
    rx: &mut PairReceiver,
    code: &PairingCode,
    joiner_fp: &CertFingerprint,
    host_fp: &CertFingerprint,
) -> Result<(), PairingError> {
    let result = bounded(
        PAIRING_EXCHANGE_TIMEOUT,
        joiner_exchange(tx, rx, code, joiner_fp, host_fp),
    )
    .await;
    if let Err(err) = &result {
        tracing::debug!(%err, "pairing as joiner failed");
    }
    finish_quietly(tx);
    result
}

/// The joiner's exchange, unbounded.
async fn joiner_exchange(
    tx: &mut PairSender,
    rx: &mut PairReceiver,
    code: &PairingCode,
    joiner_fp: &CertFingerprint,
    host_fp: &CertFingerprint,
) -> Result<(), PairingError> {
    let (mut joiner, first) = JoinerPairing::start(code, joiner_fp, host_fp);
    tx.send(&first).await?;
    loop {
        let msg = recv_next(rx).await?;
        match joiner.on_message(msg)? {
            PairStep::Send(msgs) => send_all(tx, &msgs).await?,
            PairStep::Done(msgs) => {
                send_all(tx, &msgs).await?;
                return Ok(());
            }
        }
    }
}

/// Runs the host's side of pairing on an open `yoink-pair/1` channel.
///
/// The caller must already have run [`PeerConnection::accept_pair`], so the
/// `Hello`s are exchanged and checked. `host_fp` is this device's
/// certificate fingerprint and `joiner_fp` the connection's
/// [`PeerConnection::peer_fp`]: the fingerprint the TLS handshake proved,
/// never one taken from a message.
///
/// The joiner's first message takes one attempt from `gate` (refused with
/// `Outcome(LockedOut)` during a lockout). The lock is held only for each
/// synchronous step, never across an `.await`, and a poisoned lock is
/// recovered. Outcomes the protocol defines (`InvalidCode`, `LockedOut`)
/// are sent to the joiner before the error is returned. Only a wrong key
/// confirmation (or another message in its place) counts toward the
/// lockout. A session that ends early for any other reason (malformed
/// SPAKE2 message, stream closed, transport error, timeout) spends the
/// code but counts nothing, because no guess was tested.
///
/// `Ok` means the joiner proved it knows the shown code over this very
/// TLS connection; the caller then asks the user to approve the device and
/// stores it in the trust store. The whole exchange is bounded by
/// [`PAIRING_EXCHANGE_TIMEOUT`] ([`PairingError::TimedOut`]). The stream is
/// finished on every exit; keep the connection open a moment afterwards
/// (or until the peer closes) so the last messages are delivered.
///
/// Never log the code or anything derived from it (invariant I6).
///
/// [`PeerConnection::accept_pair`]: crate::endpoint::PeerConnection::accept_pair
/// [`PeerConnection::peer_fp`]: crate::endpoint::PeerConnection::peer_fp
pub async fn run_host_pairing(
    tx: &mut PairSender,
    rx: &mut PairReceiver,
    gate: &Mutex<HostPairingGate>,
    host_fp: &CertFingerprint,
    joiner_fp: &CertFingerprint,
) -> Result<(), PairingError> {
    run_host_pairing_with_timeout(tx, rx, gate, host_fp, joiner_fp, PAIRING_EXCHANGE_TIMEOUT).await
}

/// [`run_host_pairing`] with the exchange timeout injected, so tests can
/// use real time without waiting 30 s.
async fn run_host_pairing_with_timeout(
    tx: &mut PairSender,
    rx: &mut PairReceiver,
    gate: &Mutex<HostPairingGate>,
    host_fp: &CertFingerprint,
    joiner_fp: &CertFingerprint,
    limit: Duration,
) -> Result<(), PairingError> {
    // Lives outside the timed future so a timeout can still abandon it.
    let mut session = None;
    let result = bounded(
        limit,
        host_exchange(tx, rx, gate, host_fp, joiner_fp, &mut session),
    )
    .await;
    // Ends a session whose outcome is not recorded yet; nothing counts.
    if let Some(session) = session {
        with_gate(gate, |g| session.abandon(g));
    }
    if let Err(err) = &result {
        tracing::debug!(%err, "pairing as host failed");
    }
    finish_quietly(tx);
    result
}

/// The host's exchange, unbounded. The started session is kept in
/// `session` so the caller can abandon it however this returns.
async fn host_exchange(
    tx: &mut PairSender,
    rx: &mut PairReceiver,
    gate: &Mutex<HostPairingGate>,
    host_fp: &CertFingerprint,
    joiner_fp: &CertFingerprint,
    session: &mut Option<HostPairing>,
) -> Result<(), PairingError> {
    let first = recv_next(rx).await?;
    let host = match with_gate(gate, |g| {
        HostPairing::on_first_message(g, host_fp, joiner_fp, first)
    }) {
        Ok((host, msgs)) => {
            let host = session.insert(host);
            send_all(tx, &msgs).await?;
            host
        }
        Err((err, msgs)) => return send_then_fail(tx, &msgs, err).await,
    };
    loop {
        let msg = recv_next(rx).await?;
        match with_gate(gate, |g| host.on_message(g, msg)) {
            Ok(PairStep::Send(msgs)) => send_all(tx, &msgs).await?,
            Ok(PairStep::Done(msgs)) => {
                send_all(tx, &msgs).await?;
                return Ok(());
            }
            Err((err, msgs)) => return send_then_fail(tx, &msgs, err).await,
        }
    }
}

/// Runs `f` on the gate with the lock held for this synchronous call
/// only. A poisoned lock is recovered: every gate update is a few plain
/// field writes, so a panic elsewhere cannot leave it in a state that
/// weakens the lockout, and refusing to pair forever would be worse.
fn with_gate<R>(gate: &Mutex<HostPairingGate>, f: impl FnOnce(&mut HostPairingGate) -> R) -> R {
    let mut guard = gate.lock().unwrap_or_else(PoisonError::into_inner);
    f(&mut guard)
}

/// Bounds a pairing exchange by `limit`.
async fn bounded(
    limit: Duration,
    exchange: impl Future<Output = Result<(), PairingError>>,
) -> Result<(), PairingError> {
    match tokio::time::timeout(limit, exchange).await {
        Ok(result) => result,
        Err(_elapsed) => Err(PairingError::TimedOut),
    }
}

/// The next message; a stream the peer finished early is an error.
async fn recv_next(rx: &mut PairReceiver) -> Result<PairMessage, PairingError> {
    rx.recv()
        .await?
        .ok_or_else(|| PairingError::Transport("stream closed".to_owned()))
}

/// Sends `msgs` in order.
async fn send_all(tx: &mut PairSender, msgs: &[PairMessage]) -> Result<(), TransportError> {
    for msg in msgs {
        tx.send(msg).await?;
    }
    Ok(())
}

/// Sends the outcome messages that go with `err`, best effort, and fails
/// with `err`: the pairing error says more than a failed send would.
async fn send_then_fail(
    tx: &mut PairSender,
    msgs: &[PairMessage],
    err: PairingError,
) -> Result<(), PairingError> {
    if let Err(send_err) = send_all(tx, msgs).await {
        tracing::debug!(%send_err, "could not send the pairing outcome");
    }
    Err(err)
}

/// Finishes the stream: nothing more will be sent. Already finished or
/// gone is fine, so the result is ignored.
fn finish_quietly(tx: &mut PairSender) {
    if tx.finish().is_err() {
        tracing::trace!("pairing stream already closed");
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::time::Duration;

    use yoink_proto::{
        Capabilities, CertFingerprint, DeviceId, Hello, PairMessage, PairOutcome, ProtocolVersion,
        WireDeviceInfo,
    };
    use yoink_testkit::FakeClock;

    const JOINER_FP: CertFingerprint = CertFingerprint([0x11; 32]);
    const HOST_FP: CertFingerprint = CertFingerprint([0x22; 32]);
    const RELAY_FP: CertFingerprint = CertFingerprint([0x33; 32]);
    const RELAY_FP2: CertFingerprint = CertFingerprint([0x44; 32]);

    fn gate() -> (Arc<FakeClock>, HostPairingGate) {
        let clock = Arc::new(FakeClock::new(1_700_000_000));
        let gate = HostPairingGate::new(clock.clone()).unwrap();
        (clock, gate)
    }

    /// A valid code that differs from `code` (the next number, wrapping).
    fn wrong_code(code: &PairingCode) -> PairingCode {
        let n: u32 = code.expose_display().parse().unwrap();
        PairingCode::parse(&format!("{:06}", (n + 1) % 1_000_000)).unwrap()
    }

    fn hello() -> PairMessage {
        PairMessage::Hello(Hello {
            version: ProtocolVersion::V1,
            capabilities: Capabilities::default(),
            device: WireDeviceInfo {
                id: DeviceId([0x55; 32]),
                cert_fp: JOINER_FP,
                name: "joiner".to_string(),
            },
        })
    }

    /// What one in-memory pairing run produced.
    #[derive(Debug, Default)]
    struct Run {
        joiner: Option<Result<(), PairingError>>,
        host: Option<Result<(), PairingError>>,
        joiner_sent: Vec<PairMessage>,
        host_sent: Vec<PairMessage>,
    }

    /// Runs a whole pairing session in memory, passing messages verbatim.
    /// `joiner_view` is (the joiner's own fp, the host fp the joiner sees);
    /// `host_view` is (the host's own fp, the joiner fp the host sees).
    fn run_pairing(
        gate: &mut HostPairingGate,
        code: &PairingCode,
        joiner_view: (&CertFingerprint, &CertFingerprint),
        host_view: (&CertFingerprint, &CertFingerprint),
    ) -> Run {
        let mut run = Run::default();
        let (mut joiner, first) = JoinerPairing::start(code, joiner_view.0, joiner_view.1);
        run.joiner_sent.push(first.clone());
        let mut to_joiner: VecDeque<PairMessage> = VecDeque::new();
        let mut to_host: VecDeque<PairMessage> = VecDeque::new();
        let mut host = match HostPairing::on_first_message(gate, host_view.0, host_view.1, first) {
            Ok((host, msgs)) => {
                run.host_sent.extend(msgs.iter().cloned());
                to_joiner.extend(msgs);
                Some(host)
            }
            Err((err, msgs)) => {
                run.host_sent.extend(msgs.iter().cloned());
                to_joiner.extend(msgs);
                run.host = Some(Err(err));
                None
            }
        };
        loop {
            while let Some(msg) = to_joiner.pop_front() {
                if run.joiner.is_some() {
                    break;
                }
                match joiner.on_message(msg) {
                    Ok(PairStep::Send(msgs)) => {
                        run.joiner_sent.extend(msgs.iter().cloned());
                        to_host.extend(msgs);
                    }
                    Ok(PairStep::Done(msgs)) => {
                        run.joiner_sent.extend(msgs.iter().cloned());
                        to_host.extend(msgs);
                        run.joiner = Some(Ok(()));
                    }
                    Err(err) => run.joiner = Some(Err(err)),
                }
            }
            while let Some(msg) = to_host.pop_front() {
                let Some(host) = host.as_mut() else { break };
                if run.host.is_some() {
                    break;
                }
                match host.on_message(gate, msg) {
                    Ok(PairStep::Send(msgs)) => {
                        run.host_sent.extend(msgs.iter().cloned());
                        to_joiner.extend(msgs);
                    }
                    Ok(PairStep::Done(msgs)) => {
                        run.host_sent.extend(msgs.iter().cloned());
                        to_joiner.extend(msgs);
                        run.host = Some(Ok(()));
                    }
                    Err((err, msgs)) => {
                        run.host_sent.extend(msgs.iter().cloned());
                        to_joiner.extend(msgs);
                        run.host = Some(Err(err));
                    }
                }
            }
            // Messages to a finished side are drained and dropped above.
            if to_joiner.is_empty() && to_host.is_empty() {
                break;
            }
        }
        run
    }

    fn honest(gate: &mut HostPairingGate, code: &PairingCode) -> Run {
        run_pairing(gate, code, (&JOINER_FP, &HOST_FP), (&HOST_FP, &JOINER_FP))
    }

    fn fail_once(gate: &mut HostPairingGate) {
        let wrong = wrong_code(gate.active_code().unwrap());
        let run = honest(gate, &wrong);
        assert_eq!(run.joiner, Some(Err(PairingError::InvalidCode)));
        assert_eq!(run.host, Some(Err(PairingError::InvalidCode)));
    }

    #[test]
    fn correct_code_completes_spake2_and_key_confirmation() {
        let (_clock, mut gate) = gate();
        fail_once(&mut gate);
        assert_eq!(gate.consecutive_failures(), 1);

        let code = gate.active_code().unwrap().clone();
        let run = honest(&mut gate, &code);
        assert_eq!(run.joiner, Some(Ok(())));
        assert_eq!(run.host, Some(Ok(())));
        assert_eq!(gate.consecutive_failures(), 0, "success resets the streak");
        assert_ne!(
            gate.active_code().unwrap(),
            &code,
            "code rotated after the attempt"
        );

        // Wire shape: SpakeMsg, KeyConfirm from the joiner; SpakeMsg,
        // KeyConfirm, Outcome(Paired) from the host.
        assert!(matches!(run.joiner_sent[0], PairMessage::SpakeMsg { .. }));
        assert!(matches!(run.joiner_sent[1], PairMessage::KeyConfirm { .. }));
        assert_eq!(run.joiner_sent.len(), 2);
        assert!(matches!(run.host_sent[0], PairMessage::SpakeMsg { .. }));
        assert!(matches!(run.host_sent[1], PairMessage::KeyConfirm { .. }));
        assert_eq!(run.host_sent[2], PairMessage::Outcome(PairOutcome::Paired));
        assert_eq!(run.host_sent.len(), 3);
        // The two confirmation MACs differ (distinct labels).
        assert_ne!(run.joiner_sent[1], run.host_sent[1]);
    }

    #[test]
    fn wrong_code_fails_and_rotates_code_immediately() {
        let (_clock, mut gate) = gate();
        let shown = gate.active_code().unwrap().clone();
        let run = honest(&mut gate, &wrong_code(&shown));
        assert_eq!(run.joiner, Some(Err(PairingError::InvalidCode)));
        assert_eq!(run.host, Some(Err(PairingError::InvalidCode)));
        assert_eq!(
            run.host_sent.last(),
            Some(&PairMessage::Outcome(PairOutcome::InvalidCode))
        );
        // The host never sent its own MAC: the guesser learns only "wrong".
        assert!(
            !run.host_sent
                .iter()
                .any(|m| matches!(m, PairMessage::KeyConfirm { .. }))
        );
        assert_eq!(gate.consecutive_failures(), 1);
        assert_ne!(
            gate.active_code().unwrap(),
            &shown,
            "the code shown changed"
        );

        // The previously shown (correct) code no longer works either.
        let run = honest(&mut gate, &shown);
        assert_eq!(run.joiner, Some(Err(PairingError::InvalidCode)));
        assert_eq!(gate.consecutive_failures(), 2);
    }

    #[test]
    fn expired_code_after_five_minutes_rotates_and_rejects_old_code() {
        let (clock, mut gate) = gate();
        let old = gate.active_code().unwrap().clone();
        clock.advance(Duration::from_millis(PAIRING_CODE_TTL_MS - 1));
        assert_eq!(
            gate.active_code().unwrap(),
            &old,
            "still valid just before the TTL"
        );

        clock.advance(Duration::from_millis(1));
        let fresh = gate.active_code().unwrap().clone();
        assert_ne!(fresh, old, "rotated at five minutes");
        // Stays stable until the next rotation.
        assert_eq!(gate.active_code().unwrap(), &fresh);

        let run = honest(&mut gate, &old);
        assert_eq!(run.joiner, Some(Err(PairingError::InvalidCode)));
        assert_eq!(run.host, Some(Err(PairingError::InvalidCode)));

        // Expiry is also applied on an attempt without anyone reading the
        // code first: the old code sent after the TTL is rejected.
        let shown = gate.active_code().unwrap().clone();
        clock.advance(Duration::from_millis(PAIRING_CODE_TTL_MS));
        let run = honest(&mut gate, &shown);
        assert_eq!(run.joiner, Some(Err(PairingError::InvalidCode)));
    }

    #[test]
    fn replayed_spake_transcript_fails_verification() {
        let (_clock, mut gate) = gate();
        let code = gate.active_code().unwrap().clone();
        let recorded = honest(&mut gate, &code);
        assert_eq!(recorded.host, Some(Ok(())));

        // Replay the joiner's messages to a new host session using the
        // very same code: the host's fresh SPAKE2 randomness changes the
        // key, so the old KeyConfirm MAC fails.
        gate.set_code_for_test(code.clone());
        let (mut host, msgs) = HostPairing::on_first_message(
            &mut gate,
            &HOST_FP,
            &JOINER_FP,
            recorded.joiner_sent[0].clone(),
        )
        .unwrap();
        assert_ne!(msgs[0], recorded.host_sent[0], "fresh host randomness");
        let (err, msgs) = host
            .on_message(&mut gate, recorded.joiner_sent[1].clone())
            .unwrap_err();
        assert_eq!(err, PairingError::InvalidCode);
        assert_eq!(msgs, vec![PairMessage::Outcome(PairOutcome::InvalidCode)]);
        assert_eq!(gate.consecutive_failures(), 1);

        // Replay the host's messages to a new joiner with the same code:
        // the old host MAC does not match the new joiner's key.
        let (mut joiner, _first) = JoinerPairing::start(&code, &JOINER_FP, &HOST_FP);
        match joiner.on_message(recorded.host_sent[0].clone()).unwrap() {
            PairStep::Send(msgs) => {
                assert!(matches!(msgs[..], [PairMessage::KeyConfirm { .. }]));
            }
            PairStep::Done(_) => panic!("joiner finished early"),
        }
        assert_eq!(
            joiner.on_message(recorded.host_sent[1].clone()),
            Err(PairingError::ConfirmationFailed)
        );
        // After a failure nothing more is accepted, not even Paired.
        assert_eq!(
            joiner.on_message(PairMessage::Outcome(PairOutcome::Paired)),
            Err(PairingError::UnexpectedMessage)
        );
    }

    #[test]
    fn five_consecutive_failures_trigger_60s_lockout_then_recover() {
        let (clock, mut gate) = gate();
        for _ in 0..PAIRING_MAX_FAILURES {
            assert_eq!(gate.is_locked_out(), None);
            fail_once(&mut gate);
        }
        assert_eq!(gate.is_locked_out(), Some(60));
        assert_eq!(
            gate.begin_attempt(),
            Err(PairingError::LockedOut {
                retry_after_secs: 60
            })
        );

        // Even the right code is refused during the lockout, and the
        // joiner learns how long to wait.
        let code = gate.active_code().unwrap().clone();
        let run = honest(&mut gate, &code);
        assert_eq!(
            run.host_sent,
            vec![PairMessage::Outcome(PairOutcome::LockedOut {
                retry_after_secs: 60
            })]
        );
        assert_eq!(
            run.joiner,
            Some(Err(PairingError::LockedOut {
                retry_after_secs: 60
            }))
        );
        assert_eq!(
            run.host,
            Some(Err(PairingError::LockedOut {
                retry_after_secs: 60
            }))
        );
        assert_eq!(
            gate.active_code().unwrap(),
            &code,
            "refused attempts use no code"
        );

        clock.advance(Duration::from_millis(500));
        assert_eq!(gate.is_locked_out(), Some(60), "rounds up");
        clock.advance(Duration::from_millis(58_500));
        assert_eq!(gate.is_locked_out(), Some(1));
        assert_eq!(
            gate.begin_attempt(),
            Err(PairingError::LockedOut {
                retry_after_secs: 1
            })
        );
        clock.advance(Duration::from_secs(1));
        assert_eq!(gate.is_locked_out(), None);

        let code = gate.active_code().unwrap().clone();
        let run = honest(&mut gate, &code);
        assert_eq!(run.joiner, Some(Ok(())));
        assert_eq!(run.host, Some(Ok(())));

        // A success in between resets the streak: 4 + success + 4 does
        // not lock, the fifth consecutive failure after that does.
        for _ in 0..PAIRING_MAX_FAILURES - 1 {
            fail_once(&mut gate);
        }
        let code = gate.active_code().unwrap().clone();
        assert_eq!(honest(&mut gate, &code).host, Some(Ok(())));
        for _ in 0..PAIRING_MAX_FAILURES - 1 {
            fail_once(&mut gate);
        }
        assert_eq!(gate.is_locked_out(), None);
        fail_once(&mut gate);
        assert_eq!(gate.is_locked_out(), Some(60));
    }

    #[test]
    fn relay_mitm_with_different_certificate_fingerprints_fails_mac() {
        let (_clock, mut gate) = gate();
        // The relay knows the code and forwards every message verbatim,
        // but the joiner sees the relay's certificate as the host and the
        // host sees the relay's other certificate as the joiner.
        let code = gate.active_code().unwrap().clone();
        let run = run_pairing(
            &mut gate,
            &code,
            (&JOINER_FP, &RELAY_FP),
            (&HOST_FP, &RELAY_FP2),
        );
        assert_eq!(run.host, Some(Err(PairingError::InvalidCode)));
        assert_eq!(run.joiner, Some(Err(PairingError::InvalidCode)));

        // Only one side relayed: still fails.
        let code = gate.active_code().unwrap().clone();
        let run = run_pairing(
            &mut gate,
            &code,
            (&JOINER_FP, &HOST_FP),
            (&HOST_FP, &RELAY_FP2),
        );
        assert_eq!(run.host, Some(Err(PairingError::InvalidCode)));
        let code = gate.active_code().unwrap().clone();
        let run = run_pairing(
            &mut gate,
            &code,
            (&JOINER_FP, &RELAY_FP),
            (&HOST_FP, &JOINER_FP),
        );
        assert_eq!(run.host, Some(Err(PairingError::InvalidCode)));

        // Same code, both fingerprints correct: succeeds, so the failures
        // above come from the certificate binding alone.
        let code = gate.active_code().unwrap().clone();
        let run = honest(&mut gate, &code);
        assert_eq!(run.host, Some(Ok(())));
        assert_eq!(run.joiner, Some(Ok(())));
    }

    #[test]
    fn pairing_code_debug_is_redacted_and_range_is_unbiased() {
        // Debug never shows the code.
        let (_clock, mut gate) = gate();
        let code = gate.active_code().unwrap().clone();
        let digits = code.expose_display().to_string();
        assert_eq!(format!("{code:?}"), "PairingCode(<redacted>)");
        assert_eq!(format!("{code:#?}"), "PairingCode(<redacted>)");
        let gate_debug = format!("{gate:?}");
        assert!(!gate_debug.contains(&digits), "{gate_debug}");
        assert!(gate_debug.contains("<redacted>"));
        let (joiner, first) = JoinerPairing::start(&code, &JOINER_FP, &HOST_FP);
        let joiner_debug = format!("{joiner:?}");
        assert!(
            !joiner_debug.chars().any(|c| c.is_ascii_digit()),
            "{joiner_debug}"
        );
        let (host, _msgs) =
            HostPairing::on_first_message(&mut gate, &HOST_FP, &JOINER_FP, first).unwrap();
        let host_debug = format!("{host:?}");
        assert!(
            !host_debug.chars().any(|c| c.is_ascii_digit()),
            "{host_debug}"
        );
        let err_text = PairingError::Crypto.to_string();
        assert!(!err_text.chars().any(|c| c.is_ascii_digit()));

        // Rejection sampling: exactly v >= 4_294_000_000 is rejected.
        let show = |v: u32| code_from_u32(v).map(|c| c.expose_display().to_string());
        assert_eq!(show(0).as_deref(), Some("000000"));
        assert_eq!(show(7).as_deref(), Some("000007"));
        assert_eq!(show(999_999).as_deref(), Some("999999"));
        assert_eq!(show(1_000_000).as_deref(), Some("000000"));
        assert_eq!(show(4_293_999_999).as_deref(), Some("999999"));
        assert_eq!(show(4_294_000_000), None);
        assert_eq!(show(4_294_000_001), None);
        assert_eq!(show(u32::MAX), None);
        // Every residue class has exactly 4294 accepted preimages:
        // r + k * 1_000_000 for k in 0..4294.
        for r in [0u32, 1, 123_456, 967_295, 967_296, 999_999] {
            let want = format!("{r:06}");
            assert_eq!(show(r).as_deref(), Some(want.as_str()));
            assert_eq!(show(r + 4_293 * 1_000_000).as_deref(), Some(want.as_str()));
            if let Some(beyond) = r.checked_add(4_294 * 1_000_000) {
                assert_eq!(show(beyond), None);
            }
        }

        // Generated codes: 6 ASCII digits, roughly uniform first digit.
        let mut buckets = [0u32; 10];
        for _ in 0..10_000 {
            let code = PairingCode::generate_os_random().unwrap();
            let text = code.expose_display();
            assert_eq!(text.len(), 6);
            assert!(text.bytes().all(|b| b.is_ascii_digit()), "{text}");
            buckets[usize::from(text.as_bytes()[0] - b'0')] += 1;
        }
        let chi_square: f64 = buckets
            .iter()
            .map(|&n| {
                let d = f64::from(n) - 1_000.0;
                d * d / 1_000.0
            })
            .sum();
        // 9 degrees of freedom; 60 is far beyond p = 1e-8.
        assert!(chi_square < 60.0, "chi2 {chi_square}, buckets {buckets:?}");
    }

    #[test]
    fn parse_accepts_spaced_input_and_rejects_malformed() {
        for ok in [
            "123456",
            "123 456",
            "123-456",
            " 1 2 3 4 5 6 ",
            "12-34-56",
            "000000",
        ] {
            let code = PairingCode::parse(ok).unwrap();
            let want: String = ok.chars().filter(char::is_ascii_digit).collect();
            assert_eq!(code.expose_display(), want);
        }
        assert_eq!(PairingCode::parse("123 456"), PairingCode::parse("123456"));
        for bad in [
            "",
            "12345",
            "1234567",
            "12345a",
            "abcdef",
            "123\t456",
            "123_456",
            "１２３４５６",
            "12345٦",
            "+12345",
            "-",
            "      ",
            "123456 7",
        ] {
            assert_eq!(
                PairingCode::parse(bad),
                Err(PairingError::MalformedCode),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn out_of_order_and_malformed_messages_are_rejected() {
        let (_clock, mut gate) = gate();
        let shown = gate.active_code().unwrap().clone();

        // Host: anything but SpakeMsg first is refused without using up the
        // code or counting as a failure.
        for first in [
            PairMessage::KeyConfirm { mac: [7; 32] },
            hello(),
            PairMessage::Outcome(PairOutcome::Paired),
        ] {
            let (err, msgs) =
                HostPairing::on_first_message(&mut gate, &HOST_FP, &JOINER_FP, first).unwrap_err();
            assert_eq!(err, PairingError::UnexpectedMessage);
            assert!(msgs.is_empty());
        }
        assert_eq!(gate.active_code().unwrap(), &shown);
        assert_eq!(gate.consecutive_failures(), 0);

        // Host: a garbage or reflected-side payload is a crypto error. It
        // used up the code but tested no guess, so it does not count.
        let mut b_side = [0xffu8; 33];
        b_side[0] = 0x42;
        for payload in [[0xffu8; 33], [0u8; 33], b_side] {
            let (err, _msgs) = HostPairing::on_first_message(
                &mut gate,
                &HOST_FP,
                &JOINER_FP,
                PairMessage::SpakeMsg { payload },
            )
            .unwrap_err();
            assert_eq!(err, PairingError::Crypto);
        }
        assert_ne!(gate.active_code().unwrap(), &shown, "the code was used up");
        assert_eq!(gate.consecutive_failures(), 0);
        // A side-A message that is not a valid point: never panics.
        let mut a_side = [0xffu8; 33];
        a_side[0] = 0x41;
        match HostPairing::on_first_message(
            &mut gate,
            &HOST_FP,
            &JOINER_FP,
            PairMessage::SpakeMsg { payload: a_side },
        ) {
            Err((err, _)) => assert_eq!(err, PairingError::Crypto),
            Ok((mut host, _)) => {
                let (err, _) = host
                    .on_message(&mut gate, PairMessage::KeyConfirm { mac: [0; 32] })
                    .unwrap_err();
                assert_eq!(err, PairingError::InvalidCode);
            }
        }

        // Host: after SpakeMsg, Hello or a second SpakeMsg is unexpected,
        // and the session is over afterwards.
        let (_clock, mut gate) = self::gate();
        let code = gate.active_code().unwrap().clone();
        let (_joiner, first) = JoinerPairing::start(&code, &JOINER_FP, &HOST_FP);
        let (mut host, _) =
            HostPairing::on_first_message(&mut gate, &HOST_FP, &JOINER_FP, first.clone()).unwrap();
        let (err, _) = host.on_message(&mut gate, hello()).unwrap_err();
        assert_eq!(err, PairingError::UnexpectedMessage);
        assert_eq!(gate.consecutive_failures(), 1, "the attempt counts");
        let (err, _) = host.on_message(&mut gate, first.clone()).unwrap_err();
        assert_eq!(err, PairingError::UnexpectedMessage);
        assert_eq!(gate.consecutive_failures(), 1, "counted once");

        let (_joiner, first) = JoinerPairing::start(&code, &JOINER_FP, &HOST_FP);
        let (mut host, _) =
            HostPairing::on_first_message(&mut gate, &HOST_FP, &JOINER_FP, first.clone()).unwrap();
        let (err, _) = host.on_message(&mut gate, first).unwrap_err();
        assert_eq!(err, PairingError::UnexpectedMessage);

        // Joiner: KeyConfirm, Hello or Paired before the host's SpakeMsg.
        for early in [
            PairMessage::KeyConfirm { mac: [7; 32] },
            hello(),
            PairMessage::Outcome(PairOutcome::Paired),
        ] {
            let (mut joiner, _) = JoinerPairing::start(&code, &JOINER_FP, &HOST_FP);
            assert_eq!(
                joiner.on_message(early),
                Err(PairingError::UnexpectedMessage)
            );
        }
        // Joiner: its own message reflected, or garbage, is a crypto error.
        let (mut joiner, own) = JoinerPairing::start(&code, &JOINER_FP, &HOST_FP);
        assert_eq!(joiner.on_message(own), Err(PairingError::Crypto));
        for payload in [[0xffu8; 33], [0u8; 33]] {
            let (mut joiner, _) = JoinerPairing::start(&code, &JOINER_FP, &HOST_FP);
            assert_eq!(
                joiner.on_message(PairMessage::SpakeMsg { payload }),
                Err(PairingError::Crypto)
            );
        }

        // Joiner: Paired without the host's MAC is refused, and so is the
        // joiner's own MAC reflected back.
        let (_clock, mut gate) = self::gate();
        let code = gate.active_code().unwrap().clone();
        let (mut joiner, first) = JoinerPairing::start(&code, &JOINER_FP, &HOST_FP);
        let (_host, host_msgs) =
            HostPairing::on_first_message(&mut gate, &HOST_FP, &JOINER_FP, first).unwrap();
        let sent = match joiner.on_message(host_msgs[0].clone()).unwrap() {
            PairStep::Send(msgs) => msgs,
            PairStep::Done(_) => panic!("joiner finished early"),
        };
        let mut reflecting = {
            let (mut j, first) = JoinerPairing::start(&code, &JOINER_FP, &HOST_FP);
            let (_h, msgs) =
                HostPairing::on_first_message(&mut gate, &HOST_FP, &JOINER_FP, first).unwrap();
            let own = match j.on_message(msgs[0].clone()).unwrap() {
                PairStep::Send(msgs) => msgs,
                PairStep::Done(_) => panic!("joiner finished early"),
            };
            (j, own)
        };
        assert_eq!(
            reflecting.0.on_message(reflecting.1.remove(0)),
            Err(PairingError::ConfirmationFailed)
        );
        assert_eq!(
            joiner.on_message(PairMessage::Outcome(PairOutcome::Paired)),
            Err(PairingError::UnexpectedMessage)
        );
        assert!(matches!(sent[..], [PairMessage::KeyConfirm { .. }]));
        // A failed joiner stays failed.
        assert_eq!(
            joiner.on_message(PairMessage::Outcome(PairOutcome::Paired)),
            Err(PairingError::UnexpectedMessage)
        );

        // A host session dropped mid-way tested no guess and does not
        // count; abandoning a finished one changes nothing either.
        let (_clock, mut gate) = self::gate();
        let code = gate.active_code().unwrap().clone();
        let (_joiner, first) = JoinerPairing::start(&code, &JOINER_FP, &HOST_FP);
        let (host, _) =
            HostPairing::on_first_message(&mut gate, &HOST_FP, &JOINER_FP, first).unwrap();
        host.abandon(&mut gate);
        assert_eq!(gate.consecutive_failures(), 0);
        let code = gate.active_code().unwrap().clone();
        let (_joiner, first) = JoinerPairing::start(&code, &JOINER_FP, &HOST_FP);
        let (mut host, _) =
            HostPairing::on_first_message(&mut gate, &HOST_FP, &JOINER_FP, first).unwrap();
        let _ = host.on_message(&mut gate, hello()).unwrap_err();
        assert_eq!(gate.consecutive_failures(), 1);
        host.abandon(&mut gate);
        assert_eq!(gate.consecutive_failures(), 1);
    }

    /// Feeds the host a first message that is not a valid SPAKE2 message.
    fn junk_first_message(gate: &mut HostPairingGate) {
        let (err, msgs) = HostPairing::on_first_message(
            gate,
            &HOST_FP,
            &JOINER_FP,
            PairMessage::SpakeMsg {
                payload: [0xff; 33],
            },
        )
        .unwrap_err();
        assert_eq!(err, PairingError::Crypto);
        assert!(msgs.is_empty());
    }

    /// Starts a session with a joiner that knows the shown code, receives
    /// the host's SPAKE2 reply, then drops the connection.
    fn abandon_after_host_reply(gate: &mut HostPairingGate) {
        let code = gate.active_code().unwrap().clone();
        let (_joiner, first) = JoinerPairing::start(&code, &JOINER_FP, &HOST_FP);
        let (host, msgs) =
            HostPairing::on_first_message(gate, &HOST_FP, &JOINER_FP, first).unwrap();
        assert!(matches!(msgs[..], [PairMessage::SpakeMsg { .. }]));
        host.abandon(gate);
    }

    #[test]
    fn junk_first_messages_never_lock_out() {
        let (_clock, mut gate) = gate();
        for _ in 0..PAIRING_MAX_FAILURES * 4 {
            let before = gate.active_code().unwrap().clone();
            junk_first_message(&mut gate);
            assert_ne!(
                gate.active_code().unwrap(),
                &before,
                "each attempt uses up its code"
            );
        }
        assert_eq!(gate.is_locked_out(), None);
        assert_eq!(gate.consecutive_failures(), 0);

        // An honest joiner can still pair right away.
        let code = gate.active_code().unwrap().clone();
        assert_eq!(honest(&mut gate, &code).host, Some(Ok(())));
    }

    #[test]
    fn abandon_after_receiving_host_spake_does_not_count() {
        let (_clock, mut gate) = gate();
        for _ in 0..PAIRING_MAX_FAILURES * 4 {
            let before = gate.active_code().unwrap().clone();
            abandon_after_host_reply(&mut gate);
            assert_ne!(
                gate.active_code().unwrap(),
                &before,
                "each attempt uses up its code"
            );
        }
        assert_eq!(gate.is_locked_out(), None);
        assert_eq!(gate.consecutive_failures(), 0);

        let code = gate.active_code().unwrap().clone();
        assert_eq!(honest(&mut gate, &code).host, Some(Ok(())));
    }

    #[test]
    fn five_wrong_code_key_confirms_lock_out_despite_junk_and_abandons() {
        let (_clock, mut gate) = gate();
        // Junk and abandoned sessions in between neither count nor reset
        // the streak of real wrong guesses.
        for _ in 0..PAIRING_MAX_FAILURES - 1 {
            fail_once(&mut gate);
            junk_first_message(&mut gate);
            abandon_after_host_reply(&mut gate);
        }
        assert_eq!(gate.consecutive_failures(), PAIRING_MAX_FAILURES - 1);
        assert_eq!(gate.is_locked_out(), None);
        fail_once(&mut gate);
        assert_eq!(gate.is_locked_out(), Some(60));
    }

    fn broken_source() -> Result<PairingCode, PairingError> {
        Err(PairingError::RandomUnavailable)
    }

    /// Yields "111111" on its first call, then fails like a broken RNG.
    fn one_code_then_broken() -> Result<PairingCode, PairingError> {
        use std::sync::atomic::{AtomicU32, Ordering};
        static CALLS: AtomicU32 = AtomicU32::new(0);
        if CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
            PairingCode::parse("111111")
        } else {
            Err(PairingError::RandomUnavailable)
        }
    }

    #[test]
    fn random_source_failure_is_an_error_and_never_reuses_a_spent_code() {
        // Code generation: a dead source, a source stuck in the rejected
        // range and a source that recovers.
        assert_eq!(
            PairingCode::generate_from(|| None),
            Err(PairingError::RandomUnavailable)
        );
        assert_eq!(
            PairingCode::generate_from(|| Some(u32::MAX)),
            Err(PairingError::RandomUnavailable)
        );
        let mut failures = 0;
        let recovered = PairingCode::generate_from(|| {
            failures += 1;
            (failures > 10).then_some(42)
        });
        assert_eq!(recovered.unwrap().expose_display(), "000042");

        // Constant-time equality still compares the digits.
        let a = PairingCode::parse("123456").unwrap();
        assert_eq!(a, PairingCode::parse("123 456").unwrap());
        assert_ne!(a, PairingCode::parse("123457").unwrap());
        assert_ne!(a, PairingCode::parse("023456").unwrap());
        assert!(!ct_eq(b"123456", b"12345"));

        // A gate cannot start without a code.
        let clock = Arc::new(FakeClock::new(1_700_000_000));
        assert_eq!(
            HostPairingGate::with_code_source(clock.clone(), broken_source).unwrap_err(),
            PairingError::RandomUnavailable
        );

        // RNG fails after start: nothing is used up, nothing is counted,
        // the joiner gets no misleading outcome.
        let (clock, mut gate) = gate();
        let shown = gate.active_code().unwrap().clone();
        gate.code_source = broken_source;
        assert_eq!(gate.rotate().unwrap_err(), PairingError::RandomUnavailable);
        assert_eq!(gate.active_code().unwrap(), &shown, "unused code kept");
        assert_eq!(gate.begin_attempt(), Err(PairingError::RandomUnavailable));
        let (_joiner, first) = JoinerPairing::start(&shown, &JOINER_FP, &HOST_FP);
        let (err, msgs) =
            HostPairing::on_first_message(&mut gate, &HOST_FP, &JOINER_FP, first).unwrap_err();
        assert_eq!(err, PairingError::RandomUnavailable);
        assert!(msgs.is_empty());
        assert_eq!(gate.consecutive_failures(), 0);
        assert_eq!(gate.active_code().unwrap(), &shown);

        // An expired code is never shown or accepted when no new one can
        // be drawn.
        clock.advance(Duration::from_millis(PAIRING_CODE_TTL_MS));
        assert_eq!(gate.active_code(), Err(PairingError::RandomUnavailable));
        assert_eq!(gate.begin_attempt(), Err(PairingError::RandomUnavailable));
        let run = honest(&mut gate, &shown);
        assert_eq!(run.host, Some(Err(PairingError::RandomUnavailable)));
        assert_eq!(run.joiner, None, "nothing sent, joiner still waiting");

        // A source that keeps returning the current code cannot rotate.
        gate.set_code_for_test(PairingCode::parse("123456").unwrap());
        gate.code_source = || PairingCode::parse("123456");
        assert_eq!(gate.rotate().unwrap_err(), PairingError::RandomUnavailable);

        // An attempt hands out a code only together with its replacement:
        // the RNG dies right after, yet the spent code is never accepted.
        gate.set_code_for_test(PairingCode::parse("000000").unwrap());
        gate.code_source = one_code_then_broken;
        let spent = gate.begin_attempt().unwrap();
        assert_eq!(spent.expose_display(), "000000");
        assert_eq!(gate.active_code().unwrap().expose_display(), "111111");
        assert_eq!(gate.begin_attempt(), Err(PairingError::RandomUnavailable));
        gate.code_source = PairingCode::generate_os_random;
        let run = honest(&mut gate, &spent);
        assert_eq!(run.host, Some(Err(PairingError::InvalidCode)));
        assert_eq!(run.joiner, Some(Err(PairingError::InvalidCode)));

        // Once the source works again, pairing works again.
        let code = gate.active_code().unwrap().clone();
        assert_eq!(honest(&mut gate, &code).host, Some(Ok(())));
    }

    /// The async drivers over real loopback QUIC (`yoink-pair/1`).
    mod quic_tests {
        use std::future::Future;
        use std::net::SocketAddr;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        use yoink_proto::{
            Capabilities, CertFingerprint, Hello, PairMessage, ProtocolVersion, WireDeviceInfo,
        };
        use yoink_testkit::FakeClock;

        use super::super::*;
        use super::wrong_code;
        use crate::endpoint::{
            Alpn, ERR_NORMAL, PairReceiver, PairSender, PeerConnection, PinSet, TransportEndpoint,
        };
        use crate::identity::DeviceIdentity;

        /// Guard against a hang; never used for timing.
        const GUARD: Duration = Duration::from_secs(15);

        async fn guard<F: Future>(f: F) -> F::Output {
            tokio::time::timeout(GUARD, f)
                .await
                .expect("operation hung past the test guard")
        }

        /// One loopback endpoint with its identity.
        struct Node {
            id: DeviceIdentity,
            ep: TransportEndpoint,
            hello: Hello,
        }

        impl Node {
            fn new(name: &str) -> Self {
                let id = DeviceIdentity::generate(&FakeClock::new(1_700_000_000)).unwrap();
                let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
                let ep = TransportEndpoint::bind(loopback, &id, PinSet::new()).unwrap();
                let hello = Hello {
                    version: ProtocolVersion::V1,
                    capabilities: Capabilities::default(),
                    device: WireDeviceInfo {
                        id: id.device_id(),
                        cert_fp: id.cert_fingerprint(),
                        name: name.to_owned(),
                    },
                };
                Self { id, ep, hello }
            }

            fn fp(&self) -> CertFingerprint {
                self.id.cert_fingerprint()
            }
        }

        /// One side of an open pairing channel, `Hello` already exchanged.
        struct Side {
            node: Node,
            conn: PeerConnection,
            tx: PairSender,
            rx: PairReceiver,
        }

        /// The joiner dials the host with `yoink-pair/1` and both run the
        /// `Hello` exchange. Returns `(joiner, host)`.
        async fn open_channel() -> (Side, Side) {
            let joiner = Node::new("joiner");
            let host = Node::new("host");
            let host_addr = host.ep.local_addr().unwrap();
            let (dialed, accepted) = guard(async {
                tokio::join!(
                    joiner.ep.dial(host_addr, Alpn::Pair, None),
                    host.ep.accept()
                )
            })
            .await;
            let jc = dialed.unwrap();
            let hc = accepted.expect("endpoint closed").unwrap();
            let (opened, accepted) = guard(async {
                tokio::join!(jc.open_pair(&joiner.hello), hc.accept_pair(&host.hello))
            })
            .await;
            let (jtx, jrx, _) = opened.unwrap();
            let (htx, hrx, _) = accepted.unwrap();
            (
                Side {
                    node: joiner,
                    conn: jc,
                    tx: jtx,
                    rx: jrx,
                },
                Side {
                    node: host,
                    conn: hc,
                    tx: htx,
                    rx: hrx,
                },
            )
        }

        fn new_gate() -> Mutex<HostPairingGate> {
            let clock = Arc::new(FakeClock::new(1_700_000_000));
            Mutex::new(HostPairingGate::new(clock).unwrap())
        }

        fn failures(gate: &Mutex<HostPairingGate>) -> u32 {
            gate.lock().unwrap().consecutive_failures()
        }

        fn shown_code(gate: &Mutex<HostPairingGate>) -> PairingCode {
            gate.lock().unwrap().active_code().unwrap().clone()
        }

        /// Runs both drivers concurrently over one channel; each side uses
        /// the fingerprint its own connection proved for the peer.
        async fn run_both(
            joiner: &mut Side,
            host: &mut Side,
            gate: &Mutex<HostPairingGate>,
            code: &PairingCode,
        ) -> (Result<(), PairingError>, Result<(), PairingError>) {
            let joiner_fp = joiner.node.fp();
            let host_fp = host.node.fp();
            assert_eq!(joiner.conn.peer_fp, host_fp);
            assert_eq!(host.conn.peer_fp, joiner_fp);
            let joiner_peer = joiner.conn.peer_fp;
            let host_peer = host.conn.peer_fp;
            guard(async {
                tokio::join!(
                    run_joiner_pairing(
                        &mut joiner.tx,
                        &mut joiner.rx,
                        code,
                        &joiner_fp,
                        &joiner_peer
                    ),
                    run_host_pairing(&mut host.tx, &mut host.rx, gate, &host_fp, &host_peer)
                )
            })
            .await
        }

        #[tokio::test]
        async fn quic_pairing_succeeds_end_to_end_over_loopback() {
            let (mut joiner, mut host) = open_channel().await;
            let gate = new_gate();
            // A failure first, so the success visibly resets the streak.
            gate.lock().unwrap().begin_attempt().unwrap();
            gate.lock().unwrap().record_outcome(false);
            let code = shown_code(&gate);

            let (j, h) = run_both(&mut joiner, &mut host, &gate, &code).await;
            assert_eq!(j, Ok(()));
            assert_eq!(h, Ok(()));
            assert_eq!(failures(&gate), 0, "success resets the streak");
            assert_ne!(shown_code(&gate), code, "code rotated after the attempt");

            // Both sides finished the stream after pairing.
            assert_eq!(guard(joiner.rx.recv()).await.unwrap(), None);
            assert_eq!(guard(host.rx.recv()).await.unwrap(), None);
        }

        #[tokio::test]
        async fn quic_pairing_wrong_code_reports_invalid_code_on_both_sides() {
            let (mut joiner, mut host) = open_channel().await;
            let gate = new_gate();
            let shown = shown_code(&gate);
            let wrong = wrong_code(&shown);

            let (j, h) = run_both(&mut joiner, &mut host, &gate, &wrong).await;
            assert_eq!(j, Err(PairingError::InvalidCode));
            assert_eq!(h, Err(PairingError::InvalidCode));
            assert_eq!(failures(&gate), 1);
            assert_ne!(shown_code(&gate), shown, "the shown code rotated");
        }

        #[tokio::test]
        async fn quic_locked_out_host_reports_lockout_to_joiner() {
            let (mut joiner, mut host) = open_channel().await;
            let gate = new_gate();
            for _ in 0..PAIRING_MAX_FAILURES {
                let mut g = gate.lock().unwrap();
                g.begin_attempt().unwrap();
                g.record_outcome(false);
            }
            assert_eq!(gate.lock().unwrap().is_locked_out(), Some(60));
            // Even the right code is refused during a lockout.
            let code = shown_code(&gate);

            let (j, h) = run_both(&mut joiner, &mut host, &gate, &code).await;
            let locked = || PairingError::LockedOut {
                retry_after_secs: 60,
            };
            assert_eq!(j, Err(locked()));
            assert_eq!(h, Err(locked()));
            assert_eq!(shown_code(&gate), code, "no attempt was used");
        }

        #[tokio::test]
        async fn quic_joiner_disconnect_mid_session_does_not_count() {
            let (mut joiner, mut host) = open_channel().await;
            let gate = new_gate();
            let code = shown_code(&gate);
            let host_fp = host.node.fp();
            let host_peer = host.conn.peer_fp;
            let before = failures(&gate);

            let rogue = async {
                let (_session, first) =
                    JoinerPairing::start(&code, &joiner.node.fp(), &joiner.conn.peer_fp);
                joiner.tx.send(&first).await.unwrap();
                // The host's reply proves it started the session and used
                // up the code; then the joiner vanishes.
                let reply = joiner.rx.recv().await.unwrap();
                assert!(matches!(reply, Some(PairMessage::SpakeMsg { .. })));
                joiner.conn.close(ERR_NORMAL, b"bye");
            };
            let ((), h) = guard(async {
                tokio::join!(
                    rogue,
                    run_host_pairing(&mut host.tx, &mut host.rx, &gate, &host_fp, &host_peer)
                )
            })
            .await;
            assert!(
                matches!(h, Err(PairingError::Transport(_))),
                "expected a transport error, got {h:?}"
            );
            assert_eq!(
                failures(&gate),
                before,
                "the abandoned attempt does not count"
            );
            assert_ne!(shown_code(&gate), code, "the code was used up");
        }

        #[tokio::test]
        async fn quic_pairing_times_out_when_peer_goes_silent() {
            let (mut joiner, mut host) = open_channel().await;
            let gate = new_gate();
            let code = shown_code(&gate);
            let host_fp = host.node.fp();
            let host_peer = host.conn.peer_fp;

            let silent = async {
                let (_session, first) =
                    JoinerPairing::start(&code, &joiner.node.fp(), &joiner.conn.peer_fp);
                joiner.tx.send(&first).await.unwrap();
                let reply = joiner.rx.recv().await.unwrap();
                assert!(matches!(reply, Some(PairMessage::SpakeMsg { .. })));
                // Stays connected and says nothing more.
            };
            let ((), h) = guard(async {
                tokio::join!(
                    silent,
                    run_host_pairing_with_timeout(
                        &mut host.tx,
                        &mut host.rx,
                        &gate,
                        &host_fp,
                        &host_peer,
                        Duration::from_millis(300),
                    )
                )
            })
            .await;
            assert_eq!(h, Err(PairingError::TimedOut));
            assert_eq!(failures(&gate), 0, "the timed-out attempt does not count");
            assert!(
                joiner.conn.close_reason().is_none(),
                "joiner stayed connected"
            );
        }

        #[test]
        fn pairing_driver_futures_are_send() {
            fn assert_send<T: Send>(_: &T) {}
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let (mut joiner, mut host) = open_channel().await;
                let gate = new_gate();
                let code = shown_code(&gate);
                let (jfp, hfp) = (joiner.node.fp(), host.node.fp());
                let jf = run_joiner_pairing(&mut joiner.tx, &mut joiner.rx, &code, &jfp, &hfp);
                assert_send(&jf);
                let hf = run_host_pairing(&mut host.tx, &mut host.rx, &gate, &hfp, &jfp);
                assert_send(&hf);
            });
        }

        #[test]
        fn transport_errors_map_to_transport_variant() {
            let err = crate::endpoint::TransportError::Stream("stream ended".to_owned());
            let text = err.to_string();
            assert_eq!(PairingError::from(err), PairingError::Transport(text));
        }
    }
}
