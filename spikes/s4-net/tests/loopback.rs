//! In-process loopback tests: two quinn endpoints on 127.0.0.1.
//!
//! Covers the spike's must-prove claims:
//! - Hello exchange works over mutual TLS with self-signed certs.
//! - A peer offering the wrong ALPN fails the handshake.
//! - An unpinned certificate is refused on `yoink/1`.
//! - A mutually-pinned `yoink/1` connection succeeds.
//! - Datagrams arrive.
//! - Hostile/malformed TXT records are parsed and sanitised safely.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use s4_net::Alpn;
use s4_net::cert::{self, Fingerprint, Identity};
use s4_net::node;
use s4_net::proto::{self, Hello, Ping, read_frame, write_frame};
use s4_net::tls;

/// Stand up a server endpoint on 127.0.0.1:0 that accepts connections forever
/// and runs the full serve-side echo behaviour on each.
fn spawn_server(alpn: Alpn, pinned: HashSet<[u8; 32]>, id: &Identity) -> SocketAddr {
    let cfg = tls::server_config(alpn, id, &pinned).expect("server config");
    let ep = quinn::Endpoint::server(cfg, SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0))
        .expect("server endpoint");
    let addr = ep.local_addr().expect("server local addr");
    // Detached: the task lives until the test process ends.
    tokio::spawn(async move {
        while let Some(incoming) = ep.accept().await {
            tokio::spawn(async move {
                let _ = node::handle_incoming(incoming).await;
            });
        }
    });
    addr
}

/// Build a client endpoint with an ephemeral identity.
fn client_endpoint(alpn: Alpn, pinned: HashSet<[u8; 32]>) -> quinn::Endpoint {
    let id = cert::generate().expect("client identity");
    let cfg = tls::client_config(alpn, &id, &pinned).expect("client config");
    let mut ep =
        quinn::Endpoint::client(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)).expect("client ep");
    ep.set_default_client_config(cfg);
    ep
}

#[tokio::test]
async fn hello_exchange_works_pair_mode() {
    let server_id = cert::generate().unwrap();
    let addr = spawn_server(Alpn::Pair, HashSet::new(), &server_id);
    let ep = client_endpoint(Alpn::Pair, HashSet::new());
    let conn = ep.connect(addr, "localhost").unwrap().await.unwrap();

    assert!(tls::peer_fingerprint(&conn).is_some());
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &proto::our_hello()).await.unwrap();
    let hello: Hello = read_frame(&mut recv).await.unwrap();
    assert_eq!(hello.protocol_version, proto::PROTOCOL_VERSION);

    conn.close(0u32.into(), b"done");
}

#[tokio::test]
async fn wrong_alpn_fails_handshake() {
    // Server speaks yoink/1 only; client offers yoink-pair/1 only. TLS must
    // fail with no_application_protocol rather than silently connecting.
    let server_id = cert::generate().unwrap();
    let addr = spawn_server(Alpn::Yoink, HashSet::new(), &server_id);
    let ep = client_endpoint(Alpn::Pair, HashSet::new());

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        ep.connect(addr, "localhost").unwrap(),
    )
    .await;
    match result {
        Err(_) => panic!("handshake should fail fast, not time out"),
        Ok(Ok(_)) => panic!("connection with mismatched ALPN must not succeed"),
        Ok(Err(_)) => {}
    }
}

#[tokio::test]
async fn unpinned_cert_refused_on_yoink() {
    // Server pins a bogus fingerprint: the client's cert must be refused even
    // though the client presents a perfectly valid self-signed cert and pins
    // the real server fp.
    let server_id = cert::generate().unwrap();
    let server_fp = server_id.fingerprint();

    let mut bogus = HashSet::new();
    bogus.insert([0xAB; 32]);
    let addr = spawn_server(Alpn::Yoink, bogus, &server_id);

    let mut client_pins = HashSet::new();
    client_pins.insert(server_fp.0);
    let ep = client_endpoint(Alpn::Yoink, client_pins);

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        ep.connect(addr, "localhost").unwrap(),
    )
    .await;
    match result {
        Err(_) => panic!("refusal should fail fast, not time out"),
        Ok(Ok(conn)) => {
            // TLS 1.3: the client finishes its handshake flight before the
            // server has rejected its certificate, so `connect` can succeed —
            // the refusal lands as a connection error immediately after.
            // Assert the connection is killed instead of staying usable.
            tokio::time::timeout(Duration::from_secs(5), conn.closed())
                .await
                .expect("unpinned connection must be closed by the server");
        }
        Ok(Err(_)) => {}
    }
}

#[tokio::test]
async fn yoink_mode_accepts_mutually_pinned() {
    // Happy path: each side pins the other's fingerprint.
    let server_id = cert::generate().unwrap();
    let client_id = cert::generate().unwrap();

    let mut server_pins = HashSet::new();
    server_pins.insert(client_id.fingerprint().0);
    let addr = spawn_server(Alpn::Yoink, server_pins, &server_id);

    let mut client_pins = HashSet::new();
    client_pins.insert(server_id.fingerprint().0);
    let cfg = tls::client_config(Alpn::Yoink, &client_id, &client_pins).unwrap();
    let mut ep = quinn::Endpoint::client(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)).unwrap();
    ep.set_default_client_config(cfg);

    let conn = ep.connect(addr, "localhost").unwrap().await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &proto::our_hello()).await.unwrap();
    let _: Hello = read_frame(&mut recv).await.unwrap();
    conn.close(0u32.into(), b"done");
}

#[tokio::test]
async fn datagrams_arrive() {
    const N: u64 = 32;
    let server_id = cert::generate().unwrap();
    let addr = spawn_server(Alpn::Pair, HashSet::new(), &server_id);
    let ep = client_endpoint(Alpn::Pair, HashSet::new());
    let conn = ep.connect(addr, "localhost").unwrap().await.unwrap();

    // Hello first — mirrors production ordering.
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    write_frame(&mut send, &proto::our_hello()).await.unwrap();
    let _: Hello = read_frame(&mut recv).await.unwrap();

    for seq in 0..N {
        let body = postcard::to_allocvec(&Ping {
            seq,
            sent_nanos: proto::now_nanos(),
        })
        .unwrap();
        conn.send_datagram(body.into()).unwrap();
    }
    let mut got = 0u64;
    while got < N {
        let d = tokio::time::timeout(Duration::from_secs(5), conn.read_datagram())
            .await
            .expect("echo timed out")
            .expect("read_datagram");
        let ping: Ping = postcard::from_bytes(&d).expect("decode echo");
        assert!(ping.seq < N);
        got += 1;
    }
    conn.close(0u32.into(), b"done");
}

// ---------------------------------------------------------------------------
// TXT robustness (spike question 4)
// ---------------------------------------------------------------------------

#[test]
fn txt_sanitise_strips_control_and_bidi() {
    let dirty = "hello\u{1b}[31m\u{202e}reversed\u{202c} tail";
    let clean = proto::sanitize_hint(dirty, 64);
    assert_eq!(clean, "hello[31mreversed tail");
}

#[test]
fn txt_sanitise_caps_length() {
    let long = "x".repeat(500);
    assert_eq!(proto::sanitize_hint(&long, 64).len(), 64);
}

#[test]
fn txt_malformed_raw_record_parses_safely() {
    // Hand-craft a raw TXT record: [len][bytes] items. Includes a normal pair,
    // a bool key (no '='), an over-long item (len 200), a truncated item
    // (len byte exceeding the remaining record), and control/non-UTF8 bytes.
    let mut raw: Vec<u8> = Vec::new();
    raw.extend_from_slice(&[3u8, b'v', b'=', b'1']);
    raw.extend_from_slice(&[4u8, b'f', b'l', b'a', b'g']);
    let mut item = vec![206u8]; // len = 6 + 200
    item.extend_from_slice(b"badlng");
    item.extend_from_slice(&[b'x'; 200]);
    raw.extend_from_slice(&item);
    raw.extend_from_slice(&[250u8, b't', b'r', b'u', b'n']); // truncated tail
    let mut ctrl = vec![9u8, b'c', b't', b'r', b'l', b'=', 0x1b, 0x00, 0xff];
    raw.append(&mut ctrl);

    let props = mdns_sd::TxtProperties::from(&raw[..]);
    // Must not panic; values may be lossy but are bounded.
    let hint = proto::RoomHint::parse(|k| props.get_property_val_str(k));
    assert_eq!(hint.version.as_deref(), Some("1"));
    for p in props.iter() {
        let s = proto::sanitize_hint(p.val_str(), 64);
        assert!(s.len() <= 64);
        assert!(!s.chars().any(|c| c.is_control()));
    }
}

#[test]
fn fingerprint_hex_roundtrip() {
    let id = cert::generate().unwrap();
    let hex = id.fingerprint().to_hex();
    assert_eq!(Fingerprint::from_hex(&hex).unwrap(), id.fingerprint());
    assert!(Fingerprint::from_hex("zz").is_err());
}
