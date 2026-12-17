//! Wire format (spec 3.6): 4-byte little-endian length prefix followed by a
//! postcard-encoded body on QUIC streams, plus the `Hello` handshake message
//! and the datagram `Ping` payload. Also the TXT-record parsing/sanitising
//! shared by `browse` and the tests.

use anyhow::{Context, Result, bail};
use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Protocol version advertised in `Hello` and the `v` TXT key.
pub const PROTOCOL_VERSION: u32 = 1;

/// Control frame cap from spec 3.6. Checked *before* allocation.
pub const MAX_FRAME_LEN: usize = 64 * 1024;

/// First message on a connection (spec 3.6).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u32,
    pub capabilities: Vec<String>,
    pub device_name: String,
}

/// Datagram payload for the ping loop: sequence number + send timestamp
/// (nanoseconds since the Unix epoch — the timestamp is only informational;
/// RTT is measured against a local `Instant` table).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Ping {
    pub seq: u64,
    pub sent_nanos: u64,
}

/// Our side of the Hello exchange.
pub fn our_hello() -> Hello {
    Hello {
        protocol_version: PROTOCOL_VERSION,
        capabilities: vec!["s4-spike".to_string()],
        device_name: hostname(),
    }
}

/// Write one length-prefixed postcard frame.
pub async fn write_frame<T: Serialize>(send: &mut SendStream, msg: &T) -> Result<()> {
    let body = postcard::to_allocvec(msg).context("postcard encode")?;
    if body.len() > MAX_FRAME_LEN {
        bail!(
            "outgoing frame is {} bytes, over the 64 KiB cap",
            body.len()
        );
    }
    send.write_all(&(body.len() as u32).to_le_bytes())
        .await
        .context("writing frame length")?;
    send.write_all(&body).await.context("writing frame body")?;
    Ok(())
}

/// Read one length-prefixed postcard frame. The length is checked against the
/// 64 KiB cap *before* the body buffer is allocated (spec 3.6 rule).
pub async fn read_frame<T: DeserializeOwned>(recv: &mut RecvStream) -> Result<T> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf)
        .await
        .context("reading frame length")?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_LEN {
        bail!("peer sent frame length {len}, over the 64 KiB cap");
    }
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body)
        .await
        .context("reading frame body")?;
    postcard::from_bytes(&body).context("postcard decode")
}

/// Monotonic-ish wall-clock nanos for `Ping.sent_nanos`.
pub fn now_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// Best-effort host name for `Hello.device_name` / mDNS instance names.
pub fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}

// ---------------------------------------------------------------------------
// mDNS TXT record schema and sanitisation
// ---------------------------------------------------------------------------

/// Service type advertised by a Yoink host (spec 3.6).
pub const SERVICE_TYPE: &str = "_yoink._udp.local.";

/// Maximum characters kept from any single TXT value for display.
pub const TXT_VALUE_MAX_CHARS: usize = 64;

/// Parsed `_yoink._udp.local` TXT record. Every field is an *untrusted hint*:
/// missing keys are `None`, nothing is trusted until pairing completes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoomHint {
    /// `v`: protocol version.
    pub version: Option<String>,
    /// `rid`: room id.
    pub room_id: Option<String>,
    /// `rn`: room name (sanitised).
    pub room_name: Option<String>,
    /// `hn`: host name (sanitised).
    pub host_name: Option<String>,
    /// `mc`: member count.
    pub member_count: Option<String>,
    /// `fp`: host fingerprint prefix.
    pub fingerprint_prefix: Option<String>,
}

impl RoomHint {
    /// Parse raw `key -> value` pairs into a `RoomHint`, sanitising values for
    /// display. Works on any string map so it can be fed crafted records in
    /// tests without touching the network.
    pub fn parse<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Self {
        let get_owned = |k: &str| get(k).map(|v| sanitize_hint(v, TXT_VALUE_MAX_CHARS));
        RoomHint {
            version: get_owned("v"),
            room_id: get_owned("rid"),
            room_name: get_owned("rn"),
            host_name: get_owned("hn"),
            member_count: get_owned("mc"),
            fingerprint_prefix: get_owned("fp"),
        }
    }

    /// Parse from a resolved service's TXT properties.
    pub fn from_txt(props: &mdns_sd::TxtProperties) -> Self {
        Self::parse(|k| props.get_property_val_str(k))
    }
}

/// Strip control characters and bidirectional-override characters (bidi
/// spoofing hides the real text direction in terminals/UI), then cap the
/// length. Spec 3.6 requires this before any TXT value is displayed.
pub fn sanitize_hint(s: &str, max_chars: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !is_bidi_char(*c))
        .take(max_chars)
        .collect()
}

/// Unicode bidi/override formatting characters that can reorder or hide text.
fn is_bidi_char(c: char) -> bool {
    matches!(
        c,
        '\u{202A}'..='\u{202E}'   // LRE RLE PDF LRO RLO
        | '\u{2066}'..='\u{2069}' // LRI RLI FSI PDI
        | '\u{200E}' | '\u{200F}' // LRM RLM
        | '\u{061C}'              // ALM
    )
}
