//! s1-input — spike S1: input capture and injection on Windows.
//!
//! Subcommands:
//!   listen [--seconds N] [--swallow] [--raw]
//!   inject --x N --y M | inject --grid
//!   inject-keys
//!   drive <host:port> [--seconds N] [--swallow] [--ping-ms N] [--ping-only]
//!   receive <port>
//!   hide-cursor [--seconds N] [--method park|blank|overlay|restore]
//!   hook-health [--seconds N] [--stall-ms N]
//!
//! Safety: hooks are always unhooked on exit; mouse swallowing is backed by
//! a 2 s heartbeat watchdog inside the callback itself, and the keyboard is
//! never swallowed so Ctrl+C always works.

mod health;
mod hide;
mod hooks;
mod inject;
mod netcmd;
mod raw;
mod ringbuf;
mod state;

use std::env;
use std::process;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use windows::core::BOOL;
use windows::Win32::Foundation::POINT;
use windows::Win32::System::Console::{
    SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForSystem, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

use state::*;

unsafe extern "system" fn ctrl_handler(ctrl: u32) -> BOOL {
    // I5: never unwind across an extern "system" FFI boundary.
    std::panic::catch_unwind(|| match ctrl {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT => {
            QUIT.store(true, Ordering::SeqCst);
            BOOL(1)
        }
        _ => BOOL(0),
    })
    .unwrap_or(BOOL(0))
}

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}
fn opt_u64(args: &[String], name: &str) -> Option<u64> {
    opt(args, name).and_then(|s| s.parse().ok())
}
fn opt_i32(args: &[String], name: &str) -> Option<i32> {
    opt(args, name).and_then(|s| s.parse().ok())
}
fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn usage() -> i32 {
    eprintln!(
        "s1-input <command>\n  \
        listen [--seconds N] [--swallow] [--raw]\n  \
        inject --x N --y M | inject --grid\n  \
        inject-keys\n  \
        drive <host:port> [--seconds N] [--swallow] [--ping-ms N] [--ping-only]\n  \
        receive <port>\n  \
        hide-cursor [--seconds N] [--method park|blank|overlay|restore]\n  \
        hook-health [--seconds N] [--stall-ms N]"
    );
    2
}

fn main() {
    init_clock();
    let code = real_main();
    process::exit(code);
}

fn real_main() -> i32 {
    unsafe {
        // SAFETY: process-wide, once, before any window/coordinate work —
        // required so GetSystemMetrics and hook points are physical pixels
        // and never rescaled (spec 3.5).
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // SAFETY: handler is a valid extern fn; adds a process-wide handler.
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), true);
        let dpi = GetDpiForSystem();
        eprintln!("s1-input: per-monitor-v2 DPI aware, system DPI {dpi}");
    }

    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("listen") => {
            let swallow = flag(&args, "--swallow");
            let raw = flag(&args, "--raw");
            let secs = match (opt_u64(&args, "--seconds"), swallow) {
                (Some(s), true) if s > 60 => {
                    eprintln!("listen: refusing to swallow for >60s (safety cap)");
                    return 2;
                }
                (Some(s), _) => s,
                (None, true) => 10, // never swallow unattended for long
                (None, false) => 30,
            };
            run_listen(secs, swallow, raw)
        }
        Some("inject") => {
            if flag(&args, "--grid") {
                inject::run_inject_grid()
            } else {
                match (opt_i32(&args, "--x"), opt_i32(&args, "--y")) {
                    (Some(x), Some(y)) => inject::run_inject_point(x, y),
                    _ => usage(),
                }
            }
        }
        Some("inject-keys") => inject::run_inject_keys(),
        Some("drive") => {
            let addr = match args.get(1) {
                Some(a) if !a.starts_with('-') => a.clone(),
                _ => return usage(),
            };
            let swallow = flag(&args, "--swallow");
            let secs = match (opt_u64(&args, "--seconds"), swallow) {
                (Some(s), true) if s > 60 => {
                    eprintln!("drive: refusing to swallow for >60s (safety cap)");
                    return 2;
                }
                (Some(s), _) => s,
                (None, true) => 10,
                (None, false) => 300,
            };
            let ping_ms = opt_u64(&args, "--ping-ms").unwrap_or(1000).max(1);
            let ping_only = args.iter().any(|a| a == "--ping-only");
            if ping_only && swallow {
                eprintln!("drive: --ping-only and --swallow cannot be combined");
                return 2;
            }
            netcmd::run_drive(&addr, secs, swallow, ping_ms, ping_only)
        }
        Some("receive") => match args.get(1).and_then(|s| s.parse::<u16>().ok()) {
            Some(port) => netcmd::run_receive(port),
            None => usage(),
        },
        Some("hide-cursor") => {
            if flag(&args, "--restore") {
                return hide::run_hide(0, "restore");
            }
            let secs = opt_u64(&args, "--seconds").unwrap_or(10);
            let method = opt(&args, "--method").unwrap_or("overlay").to_string();
            hide::run_hide(secs, &method)
        }
        Some("hook-health") => {
            let secs = opt_u64(&args, "--seconds").unwrap_or(20);
            let stall = opt_u64(&args, "--stall-ms").unwrap_or(1500).min(3000);
            health::run_health(secs, stall)
        }
        _ => usage(),
    }
}

// ---------------------------------------------------------------------------
// listen
// ---------------------------------------------------------------------------

fn run_listen(seconds: u64, swallow: bool, want_raw: bool) -> i32 {
    let hook = match hooks::spawn() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("listen: {e}");
            return 1;
        }
    };
    let raw_thread = match want_raw {
        true => match raw::spawn() {
            Ok(r) => Some(r),
            Err(e) => {
                eprintln!("listen: raw sink: {e}");
                hook.stop();
                return 1;
            }
        },
        false => None,
    };
    if swallow {
        HEARTBEAT_MS.store(now_ms(), Ordering::SeqCst);
        SWALLOW_MOUSE.store(true, Ordering::SeqCst);
        println!("listen: MOUSE SWALLOWED for {seconds}s — keyboard stays live,");
        println!("        watchdog force-passes events if heartbeats stop >2s.");
        println!("        Move the mouse now: the cursor should not move.");
    } else {
        println!("listen: observing for {seconds}s (Ctrl+C to stop)");
    }

    let deadline = now_ms() + seconds * 1000;
    let mut counts = [0u64; 8]; // indexed by Ev.kind
    let mut injected = 0u64;
    let mut self_injected = 0u64;
    let mut moves = 0u64;
    let mut zero_delta = 0u64;
    let mut last_pos: Option<(i32, i32)> = None;
    let mut raw_during_swallow = 0u64;
    let mut freeze_origin: Option<(i32, i32)> = None;
    let mut freeze_drift = 0i32;
    let mut freeze_samples = 0u64;
    let mut next_print = now_ms() + 1000;
    let mut next_pos_sample = now_ms();

    while now_ms() < deadline && !QUIT.load(Ordering::Relaxed) {
        HEARTBEAT_MS.store(now_ms(), Ordering::Relaxed);
        while let Some(ev) = HOOK_RING.pop() {
            counts[ev.kind as usize] += 1;
            if ev.flags & FLAG_INJECTED != 0 {
                injected += 1;
            }
            if ev.flags & FLAG_SELF != 0 {
                self_injected += 1;
            }
            if ev.kind == EV_MOVE {
                moves += 1;
                if let Some((lx, ly)) = last_pos {
                    if ev.x == lx && ev.y == ly {
                        zero_delta += 1;
                    }
                }
                last_pos = Some((ev.x, ev.y));
            }
        }
        while let Some(ev) = RAW_RING.pop() {
            counts[ev.kind as usize] += 1;
            if ev.kind == EV_RAW_MOVE && swallow {
                raw_during_swallow += 1;
            }
        }
        if swallow && now_ms() >= next_pos_sample {
            next_pos_sample = now_ms() + 100;
            let mut pt = POINT::default();
            // SAFETY: valid out-pointer.
            if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                freeze_samples += 1;
                match freeze_origin {
                    None => freeze_origin = Some((pt.x, pt.y)),
                    Some((ox, oy)) => {
                        freeze_drift = freeze_drift.max((pt.x - ox).abs()).max((pt.y - oy).abs());
                    }
                }
            }
        }
        if now_ms() >= next_print {
            next_print = now_ms() + 1000;
            println!(
                "  t={:>5}s move={} btn={} wheel={}/{} key={} rawmove={} rawkey={} inj={}(self={})",
                now_ms() / 1000,
                counts[EV_MOVE as usize],
                counts[EV_BUTTON as usize],
                counts[EV_WHEEL as usize],
                counts[EV_HWHEEL as usize],
                counts[EV_KEY as usize],
                counts[EV_RAW_MOVE as usize],
                counts[EV_RAW_KEY as usize],
                injected,
                self_injected,
            );
        }
        thread::sleep(Duration::from_millis(5));
    }

    // Final drain.
    while let Some(ev) = HOOK_RING.pop() {
        counts[ev.kind as usize] += 1;
        if ev.flags & FLAG_INJECTED != 0 {
            injected += 1;
        }
        if ev.flags & FLAG_SELF != 0 {
            self_injected += 1;
        }
    }
    while let Some(ev) = RAW_RING.pop() {
        counts[ev.kind as usize] += 1;
    }
    SWALLOW_MOUSE.store(false, Ordering::SeqCst);
    hook.stop();
    if let Some(r) = raw_thread {
        r.stop();
    }

    println!();
    println!("=== listen summary ===");
    println!(
        "events: move={} btn={} vwheel={} hwheel={} key={} | raw move={} raw key={} | injected={} (self={})",
        counts[EV_MOVE as usize],
        counts[EV_BUTTON as usize],
        counts[EV_WHEEL as usize],
        counts[EV_HWHEEL as usize],
        counts[EV_KEY as usize],
        counts[EV_RAW_MOVE as usize],
        counts[EV_RAW_KEY as usize],
        injected,
        self_injected,
    );
    println!(
        "ring drops: hook={} raw={}",
        HOOK_RING.dropped(),
        RAW_RING.dropped()
    );
    let (kc, ka, kp, km) = KBD_TIMING.snapshot();
    let (mc, ma, mp, mm) = MOUSE_TIMING.snapshot();
    println!("kbd   hook callback: n={kc} avg={ka}us p99={kp}us max={km}us");
    println!("mouse hook callback: n={mc} avg={ma}us p99={mp}us max={mm}us");
    println!("       (spec budget: p99 well under 200us)");
    println!("moves={moves}, zero-delta moves (position clamped at edge)={zero_delta}");
    if swallow {
        match freeze_origin {
            Some((ox, oy)) => println!(
                "SWALLOW: cursor held at ({ox},{oy}), max drift {freeze_drift}px over {freeze_samples} samples"
            ),
            None => println!("SWALLOW: no cursor samples taken"),
        }
        println!(
            "SWALLOW: raw-input move events still received while swallowing: {raw_during_swallow}"
        );
        if WATCHDOG_TRIPPED.load(Ordering::Relaxed) {
            println!("SWALLOW: watchdog tripped (this means the tool stopped heartbeating)");
        }
    }
    let mut scans = String::new();
    for (i, c) in SCAN_COUNTS.iter().enumerate() {
        let n = c.load(Ordering::Relaxed);
        if n > 0 {
            scans.push_str(&format!("0x{i:02X}:{n} "));
        }
    }
    if scans.is_empty() {
        println!("scan codes seen: none");
    } else {
        println!("scan codes seen (scan:count, never decoded to chars): {scans}");
    }
    0
}
