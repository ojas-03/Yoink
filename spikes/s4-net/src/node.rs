//! QUIC endpoint behaviour: `serve` accepts connections and echoes datagrams
//! and Ping stream frames; `connect` performs the Hello exchange and runs the
//! datagram ping loop; `bench` paces Ping frames on a stream at a target rate.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use quinn::{Connection, Endpoint, Incoming};

use crate::Alpn;
use crate::cert::{Fingerprint, Identity};
use crate::proto::{Hello, Ping, now_nanos, our_hello, read_frame, sanitize_hint, write_frame};
use crate::tls;

/// Run a QUIC endpoint accepting connections until killed.
pub async fn serve(port: u16, alpn: Alpn, pinned: HashSet<[u8; 32]>, id: &Identity) -> Result<()> {
    if alpn == Alpn::Yoink && pinned.is_empty() {
        println!("[serve] warning: yoink/1 with an empty pin set refuses every client");
    }
    let cfg = tls::server_config(alpn, id, &pinned)?;
    let listen = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port);
    let ep = Endpoint::server(cfg, listen).context("Endpoint::server failed")?;
    println!(
        "[serve] listening on {} alpn={}",
        ep.local_addr()?,
        alpn_name(alpn)
    );
    println!("[serve] our fingerprint: {}", id.fingerprint().to_hex());
    if alpn == Alpn::Yoink {
        println!("[serve] pinned client fps: {}", pinned.len());
    }

    while let Some(incoming) = ep.accept().await {
        tokio::spawn(async move {
            if let Err(e) = handle_incoming(incoming).await {
                println!("[conn] ended: {e}");
            }
        });
    }
    Ok(())
}

/// Handle one incoming connection: Hello on the first bidirectional stream,
/// then echo every datagram and every subsequent stream's Ping frames.
/// Public so the loopback tests can reuse it in-process.
pub async fn handle_incoming(incoming: Incoming) -> Result<()> {
    let conn = incoming.accept()?.await?;
    handle_conn(conn).await
}

/// Per-connection loop shared by `serve` and the tests.
pub async fn handle_conn(conn: Connection) -> Result<()> {
    let remote = conn.remote_address();
    let peer_fp = tls::peer_fingerprint(&conn);
    println!(
        "[conn] {remote} accepted; peer fp = {}",
        peer_fp.map(|f| f.to_hex()).unwrap_or_else(|| "?".into())
    );

    // First bi stream on a connection is the control channel: expect Hello,
    // answer with our Hello.
    let (mut hello_send, mut hello_recv) = conn.accept_bi().await?;
    let hello: Hello = read_frame(&mut hello_recv).await?;
    println!(
        "[conn] {remote} hello: v={} caps={:?} name={:?}",
        hello.protocol_version,
        hello.capabilities,
        sanitize_hint(&hello.device_name, 64)
    );
    if hello.protocol_version != crate::proto::PROTOCOL_VERSION {
        bail!(
            "peer speaks protocol v{}, we speak v1",
            hello.protocol_version
        );
    }
    write_frame(&mut hello_send, &our_hello()).await?;

    // Datagram echo task.
    let echo_conn = conn.clone();
    tokio::spawn(async move {
        while let Ok(d) = echo_conn.read_datagram().await {
            let _ = echo_conn.send_datagram(d);
        }
    });

    // Every further bi stream is an echo channel for Ping frames.
    loop {
        match conn.accept_bi().await {
            Ok((mut send, mut recv)) => {
                tokio::spawn(async move {
                    let _ = echo_stream(&mut send, &mut recv).await;
                });
            }
            Err(e) => {
                println!("[conn] {remote} closed: {e}");
                return Ok(());
            }
        }
    }
}

/// Echo Ping frames back on a stream until the peer finishes it.
async fn echo_stream(send: &mut quinn::SendStream, recv: &mut quinn::RecvStream) -> Result<()> {
    loop {
        match read_frame::<Ping>(recv).await {
            Ok(p) => write_frame(send, &p).await?,
            Err(_) => return Ok(()),
        }
    }
}

/// Report from the datagram ping loop.
#[derive(Debug, Default)]
pub struct DatagramStats {
    pub sent: u64,
    pub received: u64,
    pub out_of_order: u64,
    /// RTTs in receive order.
    pub rtts: Vec<Duration>,
}

impl DatagramStats {
    /// Print the latency/jitter summary the spike must report.
    pub fn report(&self, label: &str) {
        let mut us: Vec<f64> = self.rtts.iter().map(|d| d.as_secs_f64() * 1e6).collect();
        us.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let pct = |p: f64| -> f64 {
            if us.is_empty() {
                return f64::NAN;
            }
            let idx = ((us.len() as f64 - 1.0) * p).round() as usize;
            us[idx.min(us.len() - 1)]
        };
        let jitter = if self.rtts.len() > 1 {
            let sum: f64 = self
                .rtts
                .windows(2)
                .map(|w| (w[1].as_secs_f64() - w[0].as_secs_f64()).abs() * 1e6)
                .sum();
            sum / (self.rtts.len() - 1) as f64
        } else {
            f64::NAN
        };
        let lost = self.sent.saturating_sub(self.received);
        println!(
            "[{label}] sent={} received={} dropped={} out_of_order={}",
            self.sent, self.received, lost, self.out_of_order
        );
        println!(
            "[{label}] RTT us: p50={:.0} p95={:.0} p99={:.0} min={:.0} max={:.0} mean_jitter={:.0}",
            pct(0.50),
            pct(0.95),
            pct(0.99),
            us.first().copied().unwrap_or(f64::NAN),
            us.last().copied().unwrap_or(f64::NAN),
            jitter,
        );
    }
}

/// Dial `addr`, do the Hello exchange, then run the datagram ping loop:
/// `count` datagrams carrying (seq, send timestamp), echoes collected until
/// `wait` elapses.
pub async fn connect(
    addr: SocketAddr,
    alpn: Alpn,
    pin: Option<Fingerprint>,
    count: u64,
    wait: Duration,
    id: &Identity,
) -> Result<()> {
    let mut pinned = HashSet::new();
    if let Some(fp) = pin {
        pinned.insert(fp.0);
    }
    if alpn == Alpn::Yoink && pinned.is_empty() {
        println!("[connect] warning: yoink/1 with no --fp will refuse the server cert");
    }
    let cfg = tls::client_config(alpn, id, &pinned)?;
    let mut ep = Endpoint::client(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0))?;
    ep.set_default_client_config(cfg);

    println!(
        "[connect] dialing {addr} alpn={} (our fp: {})",
        alpn_name(alpn),
        id.fingerprint().to_hex()
    );
    let conn = ep.connect(addr, "localhost")?.await?;
    println!(
        "[connect] up; server fp = {}",
        tls::peer_fingerprint(&conn)
            .map(|f| f.to_hex())
            .unwrap_or_else(|| "?".into())
    );

    // Hello exchange.
    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(&mut send, &our_hello()).await?;
    let hello: Hello = read_frame(&mut recv).await?;
    println!(
        "[connect] peer hello: v={} caps={:?} name={:?}",
        hello.protocol_version,
        hello.capabilities,
        sanitize_hint(&hello.device_name, 64)
    );

    // Burst-send `count` datagrams, then collect echoes until `wait`.
    let mut sent_at: HashMap<u64, Instant> = HashMap::with_capacity(count as usize);
    let mut sent_ok = 0u64;
    for seq in 0..count {
        let ping = Ping {
            seq,
            sent_nanos: now_nanos(),
        };
        let body = postcard::to_allocvec(&ping)?;
        sent_at.insert(seq, Instant::now());
        match conn.send_datagram(body.into()) {
            Ok(()) => sent_ok += 1,
            Err(e) => {
                println!("[connect] send_datagram failed at seq {seq}: {e}");
                break;
            }
        }
    }

    let mut stats = DatagramStats {
        sent: sent_ok,
        ..Default::default()
    };
    let deadline = Instant::now() + wait;
    let mut max_seq: i64 = -1;
    while stats.received < sent_ok {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, conn.read_datagram()).await {
            Err(_elapsed) => break,
            Ok(Err(e)) => {
                println!("[connect] read_datagram error: {e}");
                break;
            }
            Ok(Ok(d)) => {
                let Ok(ping) = postcard::from_bytes::<Ping>(&d) else {
                    println!("[connect] undecodable datagram ({} bytes)", d.len());
                    continue;
                };
                stats.received += 1;
                if let Some(t) = sent_at.get(&ping.seq) {
                    stats.rtts.push(t.elapsed());
                }
                if (ping.seq as i64) < max_seq {
                    stats.out_of_order += 1;
                } else {
                    max_seq = ping.seq as i64;
                }
            }
        }
    }
    stats.report("datagrams");

    conn.close(0u32.into(), b"done");
    ep.wait_idle().await;
    Ok(())
}

/// `rate` Ping frames per second on one stream for `seconds`, echoed by the
/// peer; measures stream RTT under a sustained rate.
pub async fn bench(addr: SocketAddr, rate: u64, seconds: u64, id: &Identity) -> Result<()> {
    let cfg = tls::client_config(Alpn::Pair, id, &HashSet::new())?;
    let mut ep = Endpoint::client(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0))?;
    ep.set_default_client_config(cfg);
    let conn = ep.connect(addr, "localhost")?.await?;

    // Hello on the first stream.
    let (mut hs, mut hr) = conn.open_bi().await?;
    write_frame(&mut hs, &our_hello()).await?;
    let _: Hello = read_frame(&mut hr).await?;

    // Bench traffic on a second stream. The sender paces frames at `rate`
    // without waiting for echoes (so the rate holds regardless of RTT); the
    // receiver reads echoes concurrently and measures RTT from the
    // timestamp carried in each frame.
    let (mut send, mut recv) = conn.open_bi().await?;
    let total = rate * seconds;
    let sent = AtomicU64::new(0);
    let start = Instant::now();
    println!("[bench] sending {total} frames at {rate}/s for {seconds}s; progress every 10s");

    let sender = async {
        let mut seq = 0u64;
        while seq < total {
            let due = ((start.elapsed().as_secs_f64() * rate as f64) as u64 + 1).min(total);
            while seq < due {
                let ping = Ping {
                    seq,
                    sent_nanos: now_nanos(),
                };
                write_frame(&mut send, &ping).await?;
                seq += 1;
                sent.store(seq, Ordering::Relaxed);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        send.finish()?;
        anyhow::Ok(())
    };

    let receiver = async {
        let mut stats = DatagramStats::default();
        let mut max_seq: i64 = -1;
        let mut next_report = Duration::from_secs(10);
        loop {
            match tokio::time::timeout(Duration::from_secs(5), read_frame::<Ping>(&mut recv)).await
            {
                Ok(Ok(echo)) => {
                    stats.received += 1;
                    stats.rtts.push(Duration::from_nanos(
                        now_nanos().saturating_sub(echo.sent_nanos),
                    ));
                    if (echo.seq as i64) < max_seq {
                        stats.out_of_order += 1;
                    } else {
                        max_seq = echo.seq as i64;
                    }
                }
                // The peer finished its side after echoing everything.
                Ok(Err(_)) => break,
                Err(_) => {
                    println!("[bench] no echo for 5 s; stopping");
                    break;
                }
            }
            if start.elapsed() >= next_report {
                println!(
                    "[bench] {:>4}s  sent={} echoed={}",
                    next_report.as_secs(),
                    sent.load(Ordering::Relaxed),
                    stats.received
                );
                next_report += Duration::from_secs(10);
            }
        }
        stats
    };

    let (send_result, mut stats) = tokio::join!(sender, receiver);
    if let Err(e) = send_result {
        println!("[bench] send failed: {e}");
    }
    stats.sent = sent.load(Ordering::Relaxed);
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "[bench] {} frames echoed in {elapsed:.1}s = {:.0} frames/s",
        stats.received,
        stats.received as f64 / elapsed
    );
    stats.report("bench-streams");

    conn.close(0u32.into(), b"done");
    ep.wait_idle().await;
    Ok(())
}

fn alpn_name(alpn: Alpn) -> &'static str {
    match alpn {
        Alpn::Pair => "yoink-pair/1",
        Alpn::Yoink => "yoink/1",
    }
}
