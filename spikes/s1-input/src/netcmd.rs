//! `drive <host:port>` / `receive <port>`: a plain-TCP pair that streams
//! captured input and injects it on the far end. Line-based protocol:
//!
//! ```text
//! EV <kind> <flags> <scan> <x> <y> <data> <unix_ms>
//! P <unix_ms>        -> receiver answers "R <unix_ms>" for RTT
//! ```
//!
//! Same-machine loopback works because injected events carry INJECT_MAGIC —
//! the driver's hooks tag them FLAG_SELF so they are visibly distinguishable
//! from real input in the driver's own counters (we do not re-stream them).

use std::collections::HashSet;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use crate::inject;
use crate::state::*;

// One-way latency and RTT accumulators (receive side / drive side).
static LAT_COUNT: AtomicU64 = AtomicU64::new(0);
static LAT_TOTAL: AtomicU64 = AtomicU64::new(0);
static LAT_MAX: AtomicU64 = AtomicU64::new(0);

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
        if c > 0 { t / c } else { 0 },
        LAT_MAX.load(Ordering::Relaxed),
    )
}

// ---------------------------------------------------------------------------
// drive
// ---------------------------------------------------------------------------

pub fn run_drive(addr: &str, seconds: u64, swallow: bool) -> i32 {
    let stream = match TcpStream::connect(addr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("drive: connect {addr}: {e}");
            return 1;
        }
    };
    let _ = stream.set_nodelay(true);
    let mut out = BufWriter::new(match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("drive: try_clone: {e}");
            return 1;
        }
    });

    // Reader thread: watches for "R <ts>" pong replies and records RTT.
    let mut reader_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("drive: try_clone: {e}");
            return 1;
        }
    };
    if reader_stream.set_nonblocking(true).is_err() {
        eprintln!("drive: cannot set nonblocking");
        return 1;
    }
    let reader = thread::spawn(move || {
        let mut buf = [0u8; 256];
        let mut text = String::new();
        loop {
            match reader_stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    text.push_str(&String::from_utf8_lossy(&buf[..n]));
                    while let Some(pos) = text.find('\n') {
                        let line = text[..pos].trim().to_string();
                        text.drain(..=pos);
                        if let Some(ts) = line.strip_prefix("R ") {
                            if let Ok(t) = ts.parse::<u64>() {
                                lat_record(unix_ms().saturating_sub(t));
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let hook = match crate::hooks::spawn() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("hook thread: {e}");
            return 1;
        }
    };
    if swallow {
        HEARTBEAT_MS.store(now_ms(), Ordering::SeqCst);
        SWALLOW_MOUSE.store(true, Ordering::SeqCst);
        println!("drive: MOUSE IS SWALLOWED (watchdog 2s, Ctrl+C always works)");
    }
    println!("drive: streaming to {addr} for {seconds}s");
    let deadline = now_ms() + seconds * 1000;
    let mut sent = 0u64;
    let mut next_ping = now_ms() + 1000;
    while now_ms() < deadline && !QUIT.load(Ordering::Relaxed) {
        HEARTBEAT_MS.store(now_ms(), Ordering::Relaxed);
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
                break;
            }
            sent += 1;
        }
        if now_ms() >= next_ping {
            let line = format!("P {}\n", unix_ms());
            let _ = out.write_all(line.as_bytes());
            let _ = out.flush();
            next_ping = now_ms() + 1000;
        }
        thread::sleep(Duration::from_millis(2));
    }
    SWALLOW_MOUSE.store(false, Ordering::SeqCst);
    hook.stop();
    let _ = stream.shutdown(Shutdown::Both);
    let _ = reader.join();
    let (rc, ravg, rmax) = lat_snapshot();
    println!(
        "drive: sent {sent} events, ring dropped {}, RTT probes n={rc} avg={ravg}ms max={rmax}ms",
        HOOK_RING.dropped()
    );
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

pub fn run_receive(port: u16) -> i32 {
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
                break s;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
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
        let read_stream = match stream.try_clone() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("receive: try_clone: {e}");
                return 1;
            }
        };
        let mut reader = BufReader::new(read_stream);
        let mut writer = BufWriter::new(stream);
        let mut line = String::new();
        loop {
            if QUIT.load(Ordering::Relaxed) {
                break;
            }
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break, // peer closed
                Ok(_) => {
                    let l = line.trim();
                    if let Some(ts) = l.strip_prefix("P ") {
                        if let Ok(t) = ts.parse::<u64>() {
                            let _ = writer.write_all(format!("R {t}\n").as_bytes());
                            let _ = writer.flush();
                        }
                        continue;
                    }
                    if let Some(ev) = parse_ev(l) {
                        inject::inject_event(&ev);
                        injected += 1;
                        lat_record(unix_ms().saturating_sub(ev.ts_unix_ms));
                        match ev.kind {
                            EV_KEY => {
                                let ext = ev.flags & FLAG_EXT != 0;
                                if ev.flags & FLAG_UP != 0 {
                                    held_keys.remove(&(ev.scan, ext));
                                } else {
                                    held_keys.insert((ev.scan, ext));
                                }
                            }
                            EV_BUTTON => {
                                if ev.flags & FLAG_UP != 0 {
                                    held_buttons.remove(&ev.data);
                                } else {
                                    held_buttons.insert(ev.data);
                                }
                            }
                            _ => {}
                        }
                    }
                    if now_ms() >= next_stat {
                        let (c, a, m) = lat_snapshot();
                        println!("receive: injected={injected} latency n={c} avg={a}ms max={m}ms");
                        next_stat = now_ms() + 2000;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(e) => {
                    eprintln!("receive: read: {e}");
                    break;
                }
            }
        }
    }
    release_all(&mut held_keys, &mut held_buttons);
    let (c, a, m) = lat_snapshot();
    println!("receive: done. injected={injected} one-way latency n={c} avg={a}ms max={m}ms");
    0
}
