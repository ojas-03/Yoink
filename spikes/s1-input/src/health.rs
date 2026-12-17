//! `hook-health` — detect that a hook silently stopped being called, and
//! recover by reinstalling.
//!
//! Liveness probe: inject a harmless marked mouse event (relative 0,0 move
//! with PROBE_MAGIC in dwExtraInfo). If the installed hook is alive the
//! callback sets PROBE_SEEN within a few hundred ms. Two failure modes are
//! demonstrated:
//!
//! * external removal: another thread calls UnhookWindowsHookEx on the mouse
//!   hook handle -> probes go dead -> we post MSG_REHOOK -> probes recover.
//! * pump starvation: the hook thread stops pumping for --stall-ms (this also
//!   freezes the user's input while it lasts — keep it short) -> probes go
//!   dead; after the stall we learn whether Windows removed the hook or it
//!   recovered on its own.

use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use windows::Win32::UI::WindowsAndMessaging::{UnhookWindowsHookEx, HHOOK};

use crate::hooks::{self, MSG_REHOOK, MSG_STALL};
use crate::inject;
use crate::state::*;

/// Inject the probe event and wait for the hook callback to see it.
fn probe(timeout_ms: u64) -> bool {
    PROBE_SEEN.store(false, Ordering::SeqCst);
    inject::probe();
    let deadline = now_ms() + timeout_ms;
    while now_ms() < deadline {
        if PROBE_SEEN.load(Ordering::SeqCst) {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    PROBE_SEEN.load(Ordering::SeqCst)
}

pub fn run_health(seconds: u64, stall_ms: u64) -> i32 {
    let ht = match hooks::spawn() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("hook-health: {e}");
            return 1;
        }
    };
    println!("hook-health: probing every 400ms for {seconds}s");
    println!("  t~2s   : mouse hook unhooked from ANOTHER thread");
    println!("  ~3 dead probes -> MSG_REHOOK posted");
    println!("  t~10s  : pump stalled for {stall_ms}ms (input may freeze briefly)");
    let deadline = now_ms() + seconds * 1000;
    let mut alive = true;
    let mut alive_changes = 0u32;
    let mut dead_streak = 0u32;
    let mut last_probe = 0u64;
    let mut did_external = false;
    let mut did_rehook = false;
    let mut alive_after_rehook = false;
    let mut did_stall = false;
    let mut stall_ended_at = 0u64;
    let mut post_stall_dead = false;

    while now_ms() < deadline && !QUIT.load(Ordering::Relaxed) {
        let t = now_ms();
        if t - last_probe >= 400 {
            last_probe = t;
            let ok = probe(350);
            if ok != alive {
                alive = ok;
                alive_changes += 1;
                println!("t={t:>6}ms  hook {}", if ok { "ALIVE" } else { "DEAD" });
            }
            dead_streak = if ok { 0 } else { dead_streak + 1 };
            if did_rehook && ok {
                alive_after_rehook = true;
            }
            if did_stall && !ok && t > stall_ended_at {
                post_stall_dead = true;
            }
        }
        if !did_external && t > 2000 {
            did_external = true;
            let raw = MOUSE_HOOK_RAW.load(Ordering::SeqCst);
            if raw == 0 {
                println!("t={t}: no mouse hook handle recorded, skip external unhook");
            } else {
                // SAFETY: handle value published by the hook thread; unhooking
                // a live HHOOK from another thread is the scenario under test.
                let r = unsafe { UnhookWindowsHookEx(HHOOK(raw as _)) };
                println!("t={t}: external UnhookWindowsHookEx -> {r:?}");
            }
        }
        if did_external && !did_rehook && dead_streak >= 3 {
            did_rehook = true;
            println!("t={t}: dead hook detected ({dead_streak} failed probes) -> MSG_REHOOK");
            ht.post(MSG_REHOOK, 0);
        }
        if did_rehook && alive && !did_stall && t > 10_000 {
            did_stall = true;
            stall_ended_at = t + stall_ms + 100;
            println!("t={t}: posting MSG_STALL {stall_ms}ms — hook thread stops pumping");
            ht.post(MSG_STALL, stall_ms as usize);
        }
        thread::sleep(Duration::from_millis(20));
    }

    ht.stop();
    println!();
    println!("hook-health summary:");
    println!("  alive/dead transitions observed : {alive_changes}");
    println!(
        "  external unhook detected & recovered : {}",
        match (did_external && did_rehook, alive_after_rehook) {
            (true, true) => "yes",
            (true, false) => "detected, but hook never came back ALIVE",
            _ => "no (incomplete)",
        }
    );
    if did_stall {
        println!(
            "  after pump stall: hook {} — {}",
            if post_stall_dead {
                "was DEAD"
            } else {
                "came back alone"
            },
            if post_stall_dead {
                "Windows removed it or the queue overflowed; reinstall required"
            } else {
                "callbacks resumed once pumping resumed"
            }
        );
    }
    0
}
