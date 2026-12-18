//! `drive <host:port>` / `receive <port>`: a plain-TCP pair that streams
//! captured input and injects it on the far end. Line-based protocol:
//!
//! ```text
//! EV <kind> <flags> <scan> <x> <y> <data> <unix_ms>
//! P <unix_ms>        -> receiver answers "R <unix_ms>" for RTT
//! ```
//!
//! Same-machine loopback works because injected events carry `INJECT_MAGIC` —
//! the driver's hooks tag them `FLAG_SELF` / `FLAG_INJECTED` so they are
//! visibly distinguishable from real input in the driver's own counters (we do
//! not re-stream them).

use std::collections::HashSet;
use std::io::{self, BufWriter, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::inject;
use crate::state::*;

/// Maximum byte length of a single wire line before `\n` (invariant I8).
pub const MAX_LINE_BYTES: usize = 4096;
const MAX_HELD_KEYS: usize = 512;
const MAX_HELD_BUTTONS: usize = 16;

// One-way latency accumulators (receive side).
static LAT_COUNT: AtomicU64 = AtomicU64::new(0);
static LAT_TOTAL: AtomicU64 = AtomicU64::new(0);
static LAT_MAX: AtomicU64 = AtomicU64::new(0);

fn lat_reset() {
    LAT_COUNT.store(0, Ordering::Relaxed);
    LAT_TOTAL.store(0, Ordering::Relaxed);
    LAT_MAX.store(0, Ordering::Relaxed);
}

fn lat_record(ms: u64) {
    LAT_COUNT.fetch_add(1, Ordering::Relaxed);
    LAT_TOTAL.fetch_add(ms, Ordering::Relaxed);
    LAT_MAX.fetch_max(ms, Ordering::Relaxed);
}

fn lat_snapshot() -> (u64, u64, u64) {
    let c = LAT_COUNT.load(Ordering::Relaxed);
    let t = LAT_TOTAL.load(Ordering::Relaxed);
    (
        c,
        t.checked_div(c).unwrap_or(0),
        LAT_MAX.load(Ordering::Relaxed),
    )
}

/// Incremental `\n`-delimited frame accumulator that preserves partial trailing
/// bytes across `WouldBlock` / `TimedOut` / `Interrupted` reads while bounding
/// any unterminated line to `MAX_LINE_BYTES` (invariant I8).
struct LineFramer {
    buf: Vec<u8>,
    scan_pos: usize,
    unterminated: usize,
}

impl LineFramer {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(MAX_LINE_BYTES + 1),
            scan_pos: 0,
            unterminated: 0,
        }
    }

    fn clear_on_error(&mut self) -> io::Error {
        self.buf.clear();
        self.scan_pos = 0;
        self.unterminated = 0;
        io::Error::new(ErrorKind::InvalidData, "line exceeds MAX_LINE_BYTES")
    }

    fn feed(&mut self, chunk: &[u8]) -> io::Result<()> {
        for part in chunk.split_inclusive(|&b| b == b'\n') {
            if part.last() == Some(&b'\n') {
                let body_len = part.len() - 1;
                if self.unterminated.saturating_add(body_len) > MAX_LINE_BYTES {
                    return Err(self.clear_on_error());
                }
                self.buf.extend_from_slice(part);
                self.unterminated = 0;
            } else {
                if self.unterminated.saturating_add(part.len()) > MAX_LINE_BYTES {
                    return Err(self.clear_on_error());
                }
                self.buf.extend_from_slice(part);
                self.unterminated += part.len();
            }
        }
        Ok(())
    }

    /// Extract the next complete `\n`-terminated line (stripping any `\r`),
    /// advancing `scan_pos` across partial reads so rescans stay O(N).
    fn next_line(&mut self) -> io::Result<Option<String>> {
        let Some(rel) = self.buf[self.scan_pos..].iter().position(|&b| b == b'\n') else {
            self.scan_pos = self.buf.len();
            if self.buf.len() > MAX_LINE_BYTES {
                return Err(self.clear_on_error());
            }
            return Ok(None);
        };
        let end = self.scan_pos + rel;
        if end > MAX_LINE_BYTES {
            return Err(self.clear_on_error());
        }
        let line_end = if end > 0 && self.buf[end - 1] == b'\r' {
            end - 1
        } else {
            end
        };
        let s = String::from_utf8_lossy(&self.buf[..line_end]).into_owned();
        self.buf.drain(..=end);
        self.scan_pos = 0;
        Ok(Some(s))
    }

    /// Perform at most one underlying `read` to append bytes into the framer.
    /// Returns `Ok(true)` if the stream remains open (including on `WouldBlock`
    /// / `TimedOut` / `Interrupted` with partial bytes retained), `Ok(false)`
    /// on clean EOF (`Ok(0)`), or `Err` on socket failure / oversized line.
    fn poll_read<R: Read>(&mut self, reader: &mut R, scratch: &mut [u8]) -> io::Result<bool> {
        match reader.read(scratch) {
            Ok(0) => Ok(false),
            Ok(n) => {
                self.feed(&scratch[..n])?;
                Ok(true)
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RttStats {
    count: usize,
    min: u64,
    avg: u64,
    p50: u64,
    p95: u64,
    p99: u64,
    max: u64,
}

fn percentile_sorted(sorted: &[u64], pct: usize) -> u64 {
    let n = sorted.len();
    let idx = (n * pct).div_ceil(100).saturating_sub(1).min(n - 1);
    sorted[idx]
}

fn compute_rtt_stats(samples: &mut [u64]) -> Option<RttStats> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    let count = samples.len();
    let sum: u128 = samples.iter().map(|&x| x as u128).sum();
    Some(RttStats {
        count,
        min: samples[0],
        avg: (sum / count as u128) as u64,
        p50: percentile_sorted(samples, 50),
        p95: percentile_sorted(samples, 95),
        p99: percentile_sorted(samples, 99),
        max: samples[count - 1],
    })
}

// ---------------------------------------------------------------------------
// drive
// ---------------------------------------------------------------------------

pub fn run_drive(addr: &str, seconds: u64, swallow: bool, ping_ms: u64, ping_only: bool) -> i32 {
    let stream = match TcpStream::connect(addr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("drive: connect {addr}: {e}");
            return 1;
        }
    };
    let _ = stream.set_nodelay(true);
    // Short read timeout lets the pong reader wake sub-millisecond on incoming
    // replies while still polling `QUIT` cleanly on shutdown.
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));

    let mut out = BufWriter::new(match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("drive: try_clone: {e}");
            return 1;
        }
    });

    // Reader thread: watches for "R <ts>" pong replies and collects RTTs.
    let mut reader_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("drive: try_clone: {e}");
            return 1;
        }
    };
    let peer_gone = Arc::new(AtomicBool::new(false));
    let peer_gone_reader = Arc::clone(&peer_gone);
    let stop_reader = Arc::new(AtomicBool::new(false));
    let stop_reader_flag = Arc::clone(&stop_reader);
    let reader = thread::spawn(move || -> Vec<u64> {
        let mut rtts = Vec::new();
        let mut framer = LineFramer::new();
        let mut scratch = [0u8; 512];
        while !stop_reader_flag.load(Ordering::Relaxed) && !QUIT.load(Ordering::Relaxed) {
            loop {
                match framer.next_line() {
                    Ok(Some(line)) => {
                        if let Some(ts) = line.trim().strip_prefix("R ") {
                            if let Ok(t) = ts.parse::<u64>() {
                                rtts.push(unix_ms().saturating_sub(t));
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(_) => {
                        peer_gone_reader.store(true, Ordering::Release);
                        return rtts;
                    }
                }
            }
            match framer.poll_read(&mut reader_stream, &mut scratch) {
                Ok(true) => {}
                Ok(false) => {
                    while let Ok(Some(line)) = framer.next_line() {
                        if let Some(ts) = line.trim().strip_prefix("R ") {
                            if let Ok(t) = ts.parse::<u64>() {
                                rtts.push(unix_ms().saturating_sub(t));
                            }
                        }
                    }
                    peer_gone_reader.store(true, Ordering::Release);
                    break;
                }
                Err(_) => {
                    peer_gone_reader.store(true, Ordering::Release);
                    break;
                }
            }
        }
        rtts
    });

    // `--ping-only` measures the link without hooking: no local input is
    // captured or sent, so the PC can be used normally during a run.
    let hook = if ping_only {
        None
    } else {
        match crate::hooks::spawn() {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!("hook thread: {e}");
                stop_reader.store(true, Ordering::Release);
                let _ = stream.shutdown(Shutdown::Both);
                let _ = reader.join();
                return 1;
            }
        }
    };
    if swallow {
        HEARTBEAT_MS.store(now_ms(), Ordering::SeqCst);
        SWALLOW_MOUSE.store(true, Ordering::SeqCst);
        println!("drive: MOUSE IS SWALLOWED (watchdog 2s, Ctrl+C always works)");
    }
    let mode = if ping_only {
        "pings only, no input"
    } else {
        "input + pings"
    };
    println!("drive: streaming to {addr} for {seconds}s ({mode}, ping every {ping_ms}ms)");
    let deadline = now_ms() + seconds * 1000;
    let mut sent = 0u64;
    let mut next_ping = now_ms() + ping_ms.min(100);
    'drive: while now_ms() < deadline && !QUIT.load(Ordering::Relaxed) {
        HEARTBEAT_MS.store(now_ms(), Ordering::Relaxed);
        if peer_gone.load(Ordering::Acquire) {
            eprintln!("drive: peer went away");
            break 'drive;
        }
        while let Some(ev) = HOOK_RING.pop() {
            if ev.flags & FLAG_INJECTED != 0 {
                continue; // do not re-stream our own injections
            }
            let line = format!(
                "EV {} {} {} {} {} {} {}\n",
                ev.kind, ev.flags, ev.scan, ev.x, ev.y, ev.data, ev.ts_unix_ms
            );
            if out.write_all(line.as_bytes()).is_err() || out.flush().is_err() {
                eprintln!("drive: peer went away");
                break 'drive;
            }
            sent += 1;
        }
        if now_ms() >= next_ping {
            let line = format!("P {}\n", unix_ms());
            if out.write_all(line.as_bytes()).is_err() || out.flush().is_err() {
                eprintln!("drive: peer went away");
                break 'drive;
            }
            next_ping = now_ms() + ping_ms;
        }
        thread::sleep(Duration::from_millis(2));
    }
    SWALLOW_MOUSE.store(false, Ordering::SeqCst);
    if let Some(hook) = hook {
        hook.stop();
    }
    stop_reader.store(true, Ordering::Release);
    let _ = stream.shutdown(Shutdown::Both);
    let mut rtts = reader.join().unwrap_or_default();
    match compute_rtt_stats(&mut rtts) {
        Some(st) => println!(
            "drive: sent {sent} events, ring dropped {}, RTT (ping={}ms, n={}) min={}ms avg={}ms p50={}ms p95={}ms p99={}ms max={}ms",
            HOOK_RING.dropped(),
            ping_ms,
            st.count,
            st.min,
            st.avg,
            st.p50,
            st.p95,
            st.p99,
            st.max,
        ),
        None => println!(
            "drive: sent {sent} events, ring dropped {}, RTT (ping={}ms, n=0) no pong replies",
            HOOK_RING.dropped(),
            ping_ms,
        ),
    }
    if WATCHDOG_TRIPPED.load(Ordering::Relaxed) {
        println!("drive: watchdog tripped during run (swallow auto-released)");
    }
    0
}

// ---------------------------------------------------------------------------
// receive
// ---------------------------------------------------------------------------

fn parse_ev(line: &str) -> Option<Ev> {
    let mut it = line.split_whitespace();
    if it.next()? != "EV" {
        return None;
    }
    Some(Ev {
        kind: it.next()?.parse().ok()?,
        flags: it.next()?.parse().ok()?,
        scan: it.next()?.parse().ok()?,
        x: it.next()?.parse().ok()?,
        y: it.next()?.parse().ok()?,
        data: it.next()?.parse().ok()?,
        ts_unix_ms: it.next()?.parse().ok()?,
    })
}

fn release_all(keys: &mut HashSet<(u16, bool)>, buttons: &mut HashSet<i32>) {
    let (nk, nb) = (keys.len(), buttons.len());
    for (scan, ext) in keys.drain() {
        inject::release_key(scan, ext);
    }
    for b in buttons.drain() {
        inject::release_button(b);
    }
    if nk + nb > 0 {
        println!("receive: released {nk} held keys, {nb} held buttons (I3)");
    }
}

fn handle_received_line<W: Write>(
    line: &str,
    writer: &mut W,
    held_keys: &mut HashSet<(u16, bool)>,
    held_buttons: &mut HashSet<i32>,
    injected: &mut u64,
) {
    let l = line.trim();
    if let Some(ts) = l.strip_prefix("P ") {
        if let Ok(t) = ts.parse::<u64>() {
            let _ = writer.write_all(format!("R {t}\n").as_bytes());
            let _ = writer.flush();
        }
        return;
    }
    if let Some(ev) = parse_ev(l) {
        inject::inject_event(&ev);
        *injected += 1;
        lat_record(unix_ms().saturating_sub(ev.ts_unix_ms));
        match ev.kind {
            EV_KEY => {
                let ext = ev.flags & FLAG_EXT != 0;
                if ev.flags & FLAG_UP != 0 {
                    held_keys.remove(&(ev.scan, ext));
                } else if held_keys.len() < MAX_HELD_KEYS {
                    held_keys.insert((ev.scan, ext));
                }
            }
            EV_BUTTON => {
                if ev.flags & FLAG_UP != 0 {
                    held_buttons.remove(&ev.data);
                } else if held_buttons.len() < MAX_HELD_BUTTONS {
                    held_buttons.insert(ev.data);
                }
            }
            _ => {}
        }
    }
}

pub fn run_receive(port: u16) -> i32 {
    lat_reset();
    let listener = match TcpListener::bind(("0.0.0.0", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("receive: bind :{port}: {e}");
            return 1;
        }
    };
    let _ = listener.set_nonblocking(true);
    println!("receive: listening on :{port} (Ctrl+C to stop)");
    let stream = loop {
        if QUIT.load(Ordering::Relaxed) {
            return 0;
        }
        match listener.accept() {
            Ok((s, peer)) => {
                println!("receive: connection from {peer}");
                let _ = s.set_nodelay(true);
                // Accepted Winsock sockets inherit non-blocking mode from the
                // listener; switch to blocking with a short read timeout so
                // incoming lines wake immediately without polling sleep jitter
                // while LineFramer preserves partial reads across timeouts.
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_millis(25)));
                break s;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                eprintln!("receive: accept: {e}");
                return 1;
            }
        }
    };

    let mut held_keys: HashSet<(u16, bool)> = HashSet::new();
    let mut held_buttons: HashSet<i32> = HashSet::new();
    let mut injected = 0u64;
    let mut next_stat = now_ms() + 2000;
    {
        let mut read_stream = match stream.try_clone() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("receive: try_clone: {e}");
                return 1;
            }
        };
        let mut writer = BufWriter::new(stream);
        let mut framer = LineFramer::new();
        let mut scratch = [0u8; 4096];
        'recv: loop {
            if QUIT.load(Ordering::Relaxed) {
                break 'recv;
            }
            loop {
                match framer.next_line() {
                    Ok(Some(line)) => handle_received_line(
                        &line,
                        &mut writer,
                        &mut held_keys,
                        &mut held_buttons,
                        &mut injected,
                    ),
                    Ok(None) => break,
                    Err(e) => {
                        eprintln!("receive: framing error (disconnecting peer): {e}");
                        let _ = writer.get_ref().shutdown(Shutdown::Both);
                        break 'recv;
                    }
                }
            }
            if now_ms() >= next_stat {
                let (c, a, m) = lat_snapshot();
                println!("receive: injected={injected} latency n={c} avg={a}ms max={m}ms");
                next_stat = now_ms() + 2000;
            }
            match framer.poll_read(&mut read_stream, &mut scratch) {
                Ok(true) => {}
                Ok(false) => {
                    while let Ok(Some(line)) = framer.next_line() {
                        handle_received_line(
                            &line,
                            &mut writer,
                            &mut held_keys,
                            &mut held_buttons,
                            &mut injected,
                        );
                    }
                    break 'recv;
                }
                Err(e) => {
                    eprintln!("receive: read: {e}");
                    let _ = writer.get_ref().shutdown(Shutdown::Both);
                    break 'recv;
                }
            }
        }
    }
    release_all(&mut held_keys, &mut held_buttons);
    let (c, a, m) = lat_snapshot();
    println!("receive: done. injected={injected} one-way latency n={c} avg={a}ms max={m}ms");
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    enum Step {
        Bytes(&'static [u8]),
        Err(ErrorKind),
        Eof,
    }

    struct ScriptedReader {
        steps: VecDeque<Step>,
    }

    impl Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.steps.pop_front().unwrap_or(Step::Eof) {
                Step::Bytes(b) => {
                    let n = b.len().min(buf.len());
                    buf[..n].copy_from_slice(&b[..n]);
                    if n < b.len() {
                        self.steps.push_front(Step::Bytes(&b[n..]));
                    }
                    Ok(n)
                }
                Step::Err(kind) => Err(io::Error::from(kind)),
                Step::Eof => Ok(0),
            }
        }
    }

    #[test]
    fn line_framer_preserves_partial_lines_across_would_block_and_coalesced_chunks() {
        let mut reader = ScriptedReader {
            steps: VecDeque::from(vec![
                // Split mid-command, then WouldBlock (the exact bug that wiped
                // BufReader::read_line's buffer in the original spike).
                Step::Bytes(b"EV 1 0 0 12"),
                Step::Err(ErrorKind::WouldBlock),
                Step::Bytes(b"3 456 0 1700000001"),
                Step::Err(ErrorKind::TimedOut),
                // Finish line 1 + coalesce full ping + start of line 3 with CRLF.
                Step::Bytes(b"\nP 1700000002\r\nEV 5 "),
                Step::Err(ErrorKind::Interrupted),
                Step::Err(ErrorKind::WouldBlock),
                Step::Bytes(b"4 30 0 0 65 1700000003\n"),
                Step::Eof,
            ]),
        };

        let mut framer = LineFramer::new();
        let mut scratch = [0u8; 16]; // tiny buffer forces additional sub-splits
        let mut lines = Vec::new();
        loop {
            while let Some(line) = framer.next_line().unwrap() {
                lines.push(line);
            }
            // Verify scan_pos tracks the already-scanned prefix between reads.
            assert_eq!(framer.scan_pos, framer.buf.len());
            if !framer.poll_read(&mut reader, &mut scratch).unwrap() {
                while let Some(line) = framer.next_line().unwrap() {
                    lines.push(line);
                }
                break;
            }
        }

        assert_eq!(
            lines,
            vec![
                "EV 1 0 0 123 456 0 1700000001",
                "P 1700000002",
                "EV 5 4 30 0 0 65 1700000003",
            ]
        );
        let ev1 = parse_ev(&lines[0]).expect("first EV must parse");
        assert_eq!(
            (ev1.kind, ev1.x, ev1.y, ev1.ts_unix_ms),
            (1, 123, 456, 1700000001)
        );
        let ev2 = parse_ev(&lines[2]).expect("third EV must parse");
        assert_eq!((ev2.kind, ev2.flags, ev2.scan, ev2.data), (5, 4, 30, 65));
    }

    #[test]
    fn line_framer_rejects_unterminated_input_over_max_line_bytes_without_unbounded_growth() {
        // 1. Exact MAX_LINE_BYTES (4096) followed by '\n' succeeds.
        let mut framer = LineFramer::new();
        let exact = vec![b'a'; MAX_LINE_BYTES];
        framer.feed(&exact).unwrap();
        assert_eq!(framer.next_line().unwrap(), None);
        assert_eq!(framer.scan_pos, MAX_LINE_BYTES);
        framer.feed(b"\n").unwrap();
        let got = framer.next_line().unwrap().expect("exact 4096-byte line");
        assert_eq!(got.len(), MAX_LINE_BYTES);

        // 2. Incremental trickle past 4096 bytes without '\n' errors immediately
        //    on byte 4097 without growing capacity beyond the initial bound.
        let initial_cap = framer.buf.capacity();
        for _ in 0..MAX_LINE_BYTES {
            framer.feed(b"x").unwrap();
            assert_eq!(framer.next_line().unwrap(), None);
        }
        let err = framer.feed(b"x").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert_eq!(framer.buf.len(), 0);
        assert_eq!(framer.buf.capacity(), initial_cap);

        // 3. Single oversized chunk (1 MiB without '\n') via poll_read errors
        //    before extending the buffer — capacity stays bounded.
        let giant = vec![b'z'; 1024 * 1024];
        let mut cursor = io::Cursor::new(giant);
        let mut scratch = [0u8; 8192];
        let err = framer.poll_read(&mut cursor, &mut scratch).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert_eq!(framer.buf.len(), 0);
        assert_eq!(framer.buf.capacity(), initial_cap);
    }

    #[test]
    fn rtt_percentiles_compute_exact_min_p50_p95_p99_max() {
        assert_eq!(compute_rtt_stats(&mut []), None);

        let mut single = [17u64];
        assert_eq!(
            compute_rtt_stats(&mut single),
            Some(RttStats {
                count: 1,
                min: 17,
                avg: 17,
                p50: 17,
                p95: 17,
                p99: 17,
                max: 17,
            })
        );

        let mut hundred: Vec<u64> = (1..=100).rev().collect();
        let st = compute_rtt_stats(&mut hundred).unwrap();
        assert_eq!(st.count, 100);
        assert_eq!(st.min, 1);
        assert_eq!(st.avg, 50);
        assert_eq!(st.p50, 50);
        assert_eq!(st.p95, 95);
        assert_eq!(st.p99, 99);
        assert_eq!(st.max, 100);
    }

    #[test]
    fn tcp_nonblocking_socket_partial_writes_frame_without_drops() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let writer = thread::spawn(move || {
            let mut client = TcpStream::connect(addr).unwrap();
            let _ = client.set_nodelay(true);
            for chunk in [
                &b"EV 1 0 0 "[..],
                &b"500 600 "[..],
                &b"0 12345\nEV 5 0"[..],
                &b" 30 0 0 65 12346\nP 999"[..],
                &b"99\n"[..],
            ] {
                client.write_all(chunk).unwrap();
                client.flush().unwrap();
                thread::sleep(Duration::from_millis(8));
            }
        });

        let (mut server, _) = listener.accept().unwrap();
        server.set_nonblocking(true).unwrap();
        let mut framer = LineFramer::new();
        let mut scratch = [0u8; 64];
        let mut out = Vec::new();
        loop {
            while let Some(line) = framer.next_line().unwrap() {
                out.push(line);
            }
            match framer.poll_read(&mut server, &mut scratch) {
                Ok(true) => thread::sleep(Duration::from_millis(2)),
                Ok(false) => {
                    while let Some(line) = framer.next_line().unwrap() {
                        out.push(line);
                    }
                    break;
                }
                Err(e) => panic!("unexpected socket error: {e}"),
            }
        }
        writer.join().unwrap();
        assert_eq!(
            out,
            vec![
                "EV 1 0 0 500 600 0 12345",
                "EV 5 0 30 0 0 65 12346",
                "P 99999",
            ]
        );
    }
}
