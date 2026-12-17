//! `hook-health` — detect that a hook silently stopped being called, and
//! recover by reinstalling.
//!
//! Liveness probe: inject a harmless marked mouse event (absolute move to the
//! current cursor position with `PROBE_MAGIC` in 31-bit `dwExtraInfo`, swallowed
//! inside `mouse_inner`). If the installed hook is alive the callback sets
//! `PROBE_SEEN` within a few ms. Two failure modes are demonstrated:
//!
//! * external removal: another thread calls `UnhookWindowsHookEx` on the mouse
//!   hook handle -> probes go dead -> we post `MSG_REHOOK` -> probes recover.
//! * pump starvation: the hook thread stops pumping for `--stall-ms` (this also
//!   freezes the user's mouse briefly while Windows waits `LowLevelHooksTimeout`)
//!   -> probes go dead during the stall; after the stall we observe whether
//!   Windows silently removed the hook or whether callbacks resume on their own,
//!   and reinstall via `MSG_REHOOK` if Windows removed it.

use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use windows::Win32::UI::WindowsAndMessaging::{UnhookWindowsHookEx, HHOOK};

use crate::hooks::{self, MSG_REHOOK, MSG_STALL};
use crate::inject;
use crate::state::*;

struct ProbeArmGuard;

impl ProbeArmGuard {
    fn arm() -> Self {
        PROBE_ARMED.store(true, Ordering::Release);
        Self
    }
}

impl Drop for ProbeArmGuard {
    fn drop(&mut self) {
        PROBE_ARMED.store(false, Ordering::Release);
    }
}

/// Inject the probe event and wait for the hook callback to see it.
///
/// Returns `None` if the probe could not be injected (`GetCursorPos` or
/// `SendInput` failed, e.g. UIPI when an elevated window is focused), or
/// `Some(true/false)` when the probe was injected and either seen or timed out.
fn probe(timeout_ms: u64) -> Option<bool> {
    PROBE_SEEN.store(false, Ordering::SeqCst);
    let _armed = ProbeArmGuard::arm();
    if !inject::probe() {
        return None;
    }
    let deadline = now_ms() + timeout_ms;
    while now_ms() < deadline {
        if PROBE_SEEN.load(Ordering::SeqCst) {
            return Some(true);
        }
        thread::sleep(Duration::from_millis(5));
    }
    Some(PROBE_SEEN.load(Ordering::SeqCst))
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
    println!("  t~6s   : pump stalled for {stall_ms}ms (input may hesitate briefly)");
    let deadline = now_ms() + seconds * 1000;
    let mut alive: Option<bool> = None;
    let mut alive_changes = 0u32;
    let mut skipped_probes = 0u32;
    let mut dead_streak = 0u32;
    let mut last_probe = 0u64;
    let mut did_external = false;
    let mut did_rehook = false;
    let mut alive_after_rehook = false;
    let mut did_stall = false;
    let mut stall_ended_at = 0u64;
    let mut post_stall_dead_streak = 0u32;
    let mut post_stall_dead = false;
    let mut did_post_stall_rehook = false;
    let mut alive_after_stall = false;

    while now_ms() < deadline && !QUIT.load(Ordering::Relaxed) {
        let probe_start = now_ms();
        if last_probe == 0 || probe_start.saturating_sub(last_probe) >= 400 {
            last_probe = probe_start;
            match probe(350) {
                None => {
                    skipped_probes += 1;
                    println!(
                        "t={:>6}ms  probe inconclusive (SendInput/GetCursorPos blocked, e.g. UIPI)",
                        now_ms()
                    );
                }
                Some(ok) => {
                    let done_t = now_ms();
                    match alive {
                        None => {
                            alive = Some(ok);
                            println!(
                                "t={done_t:>6}ms  hook {}",
                                if ok { "ALIVE" } else { "DEAD" }
                            );
                        }
                        Some(prev) if prev != ok => {
                            alive = Some(ok);
                            alive_changes += 1;
                            println!(
                                "t={done_t:>6}ms  hook {}",
                                if ok { "ALIVE" } else { "DEAD" }
                            );
                        }
                        Some(_) => {}
                    }
                    dead_streak = if ok { 0 } else { dead_streak + 1 };
                    if did_rehook && !did_stall && ok {
                        alive_after_rehook = true;
                    }
                    if did_stall && probe_start > stall_ended_at {
                        if ok {
                            post_stall_dead_streak = 0;
                            alive_after_stall = true;
                        } else {
                            post_stall_dead = true;
                            post_stall_dead_streak += 1;
                        }
                    }
                }
            }
        }
        let t = now_ms();
        if !did_external && t > 2_000 {
            did_external = true;
            dead_streak = 0;
            let raw = MOUSE_HOOK_RAW.load(Ordering::SeqCst);
            if raw == 0 {
                println!("t={t:>6}ms  no mouse hook handle recorded, skip external unhook");
            } else {
                // SAFETY: handle value published by the hook thread; unhooking
                // a live HHOOK from another thread is the scenario under test.
                let r = unsafe { UnhookWindowsHookEx(HHOOK(raw as _)) };
                println!("t={t:>6}ms  external UnhookWindowsHookEx -> {r:?}");
            }
        }
        if did_external && !did_rehook && dead_streak >= 3 {
            did_rehook = true;
            println!("t={t:>6}ms  dead hook detected ({dead_streak} failed probes) -> MSG_REHOOK");
            dead_streak = 0;
            ht.post(MSG_REHOOK, 0);
        }
        if alive_after_rehook && alive == Some(true) && !did_stall && t > 6_000 {
            did_stall = true;
            stall_ended_at = t + stall_ms + 100;
            println!("t={t:>6}ms  posting MSG_STALL {stall_ms}ms — hook thread stops pumping");
            ht.post(MSG_STALL, stall_ms as usize);
        }
        if did_stall && !did_post_stall_rehook && post_stall_dead_streak >= 3 {
            did_post_stall_rehook = true;
            println!(
                "t={t:>6}ms  hook silent after stall ({post_stall_dead_streak} post-stall failed probes) -> MSG_REHOOK"
            );
            post_stall_dead_streak = 0;
            ht.post(MSG_REHOOK, 0);
        }
        thread::sleep(Duration::from_millis(20));
    }

    ht.stop();
    println!();
    println!("hook-health summary:");
    println!("  alive/dead transitions observed : {alive_changes}");
    if skipped_probes > 0 {
        println!("  inconclusive probes (UIPI/desk) : {skipped_probes}");
    }
    println!(
        "  external unhook detected & recovered : {}",
        match (did_external && did_rehook, alive_after_rehook) {
            (true, true) => "yes",
            (true, false) => "detected, but hook never came back ALIVE",
            _ => "no (incomplete)",
        }
    );
    if did_stall {
        let outcome = match (post_stall_dead, did_post_stall_rehook, alive_after_stall) {
            (false, _, true) => "came back alone — callbacks resumed once pumping resumed",
            (true, true, true) => {
                "silently removed by Windows (LowLevelHooksTimeout); MSG_REHOOK recovered ALIVE"
            }
            (true, _, false) => "was DEAD after stall and did not recover before timeout",
            _ => "stall window did not complete",
        };
        println!("  after pump stall ({stall_ms}ms)        : {outcome}");
    }
    0
}
