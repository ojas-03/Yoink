//! Shared static state for the hook callbacks.
//!
//! The callbacks touch only atomics and the SPSC rings — no locks, no
//! allocation, no logging (invariant I4). Everything here is process-global
//! because the Win32 hook procs are plain `extern "system"` functions.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::ringbuf::Ring;

/// `dwExtraInfo` marker on every SendInput we inject, so the hooks can tell
/// our own traffic from real input (and `drive`/`receive` on loopback does
/// not feed back into itself).
///
/// Must fit in 31 bits: although `MOUSEINPUT.dwExtraInfo` and
/// `MSLLHOOKSTRUCT.dwExtraInfo` are `ULONG_PTR` (`usize`), the kernel mouse
/// packet (`MOUSE_INPUT_DATA.ExtraInformation`) is a 32-bit `ULONG`, so
/// `win32k` strips bits 32..63 on every mouse injection.
pub const INJECT_MAGIC: usize = 0x594E_4B31; // "YNK1"
/// `dwExtraInfo` marker for the hook-health probe events (31-bit safe).
pub const PROBE_MAGIC: usize = 0x594E_4B32; // "YNK2"

/// Fail-open bound (invariant I1): swallowing stops when the heartbeat is
/// this stale.
pub const WATCHDOG_MS: u64 = 2_000;

static START: OnceLock<Instant> = OnceLock::new();

pub fn init_clock() {
    let _ = START.set(Instant::now());
}

/// Milliseconds since process start. Cheap (one QPC read).
pub fn now_ms() -> u64 {
    START
        .get()
        .map(|i| i.elapsed().as_millis() as u64)
        .unwrap_or(0)
}

/// Wall-clock milliseconds since the Unix epoch — the wire timestamp. Same
/// clock on both ends of a loopback run, so `receive` can measure one-way
/// latency directly.
pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---- control flags -------------------------------------------------------

/// When set, the mouse LL hook returns nonzero and swallows the event.
pub static SWALLOW_MOUSE: AtomicBool = AtomicBool::new(false);
/// Last heartbeat timestamp in `now_ms()` units, written by the owning
/// thread ~10x per second.
pub static HEARTBEAT_MS: AtomicU64 = AtomicU64::new(0);
/// Set when the watchdog forced swallowing off.
pub static WATCHDOG_TRIPPED: AtomicBool = AtomicBool::new(false);
/// Set by the console Ctrl+C handler; every loop polls it.
pub static QUIT: AtomicBool = AtomicBool::new(false);
/// Set by the mouse callback when it sees a PROBE_MAGIC event.
pub static PROBE_SEEN: AtomicBool = AtomicBool::new(false);
/// Armed only while a hook-health probe is in flight so `mouse_inner` never
/// swallows events outside an active probe window (invariant I1).
pub static PROBE_ARMED: AtomicBool = AtomicBool::new(false);

/// Raw `HHOOK` bits of the installed mouse hook so another thread can rip it
/// out from under the hook thread (hook-health demo).
pub static MOUSE_HOOK_RAW: AtomicUsize = AtomicUsize::new(0);

// ---- events --------------------------------------------------------------

pub const EV_MOVE: u8 = 1;
pub const EV_BUTTON: u8 = 2;
pub const EV_WHEEL: u8 = 3;
pub const EV_HWHEEL: u8 = 4;
pub const EV_KEY: u8 = 5;
pub const EV_RAW_MOVE: u8 = 6;
pub const EV_RAW_KEY: u8 = 7;

pub const FLAG_INJECTED: u8 = 1; // seen by Windows as injected (LLxHF_INJECTED)
pub const FLAG_SELF: u8 = 2; // injected by this process (dwExtraInfo magic)
pub const FLAG_EXT: u8 = 4; // extended scan code
pub const FLAG_UP: u8 = 8; // key/button release

/// One captured event. `Copy`, fixed size — pushed to a ring from inside the
/// hook callback with no allocation.
#[derive(Clone, Copy)]
pub struct Ev {
    pub kind: u8,
    pub flags: u8,
    pub scan: u16,
    pub x: i32,
    pub y: i32,
    /// Wheel delta, or button id (1 l, 2 r, 3 m, 4 x1, 5 x2) for EV_BUTTON.
    pub data: i32,
    pub ts_unix_ms: u64,
}

pub const EV_EMPTY: Ev = Ev {
    kind: 0,
    flags: 0,
    scan: 0,
    x: 0,
    y: 0,
    data: 0,
    ts_unix_ms: 0,
};

/// Events from the two LL hooks. Producer: the hook thread.
pub static HOOK_RING: Ring = Ring::new();
/// Events from the raw-input sink thread. Producer: the raw thread.
pub static RAW_RING: Ring = Ring::new();

/// Per-scan-code event counts (real keys only, injected traffic excluded).
/// Scan codes are the measurement subject — never decode to characters.
pub static SCAN_COUNTS: [AtomicUsize; 512] = [const { AtomicUsize::new(0) }; 512];

// ---- callback timing ------------------------------------------------------

/// Wait-free timing recorder: count, sum, max and a 4 us-bucket histogram
/// (buckets 0..=255, last is overflow) so we can compute a real p99.
pub struct TimingStats {
    count: AtomicU64,
    total_us: AtomicU64,
    max_us: AtomicU64,
    hist: [AtomicU64; 256],
}

impl TimingStats {
    pub const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            total_us: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
            hist: [const { AtomicU64::new(0) }; 256],
        }
    }

    #[inline]
    pub fn record(&self, us: u64) {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.total_us.fetch_add(us, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
        let bucket = (us / 4).min(255) as usize;
        self.hist[bucket].fetch_add(1, Ordering::Relaxed);
    }

    /// (count, avg_us, p99_us, max_us)
    pub fn snapshot(&self) -> (u64, u64, u64, u64) {
        let count = self.count.load(Ordering::Relaxed);
        let total = self.total_us.load(Ordering::Relaxed);
        let max = self.max_us.load(Ordering::Relaxed);
        let avg = total.checked_div(count).unwrap_or(0);
        let want = (count * 99 / 100).max(1);
        let mut seen = 0u64;
        let mut p99 = 0u64;
        for (i, b) in self.hist.iter().enumerate() {
            seen += b.load(Ordering::Relaxed);
            if seen >= want {
                p99 = (i as u64 + 1) * 4;
                break;
            }
        }
        (count, avg, p99, max)
    }
}

pub static KBD_TIMING: TimingStats = TimingStats::new();
pub static MOUSE_TIMING: TimingStats = TimingStats::new();

/// True while swallowing is armed and the heartbeat is fresh. Called from the
/// mouse hook callback.
#[inline]
pub fn swallow_active() -> bool {
    if !SWALLOW_MOUSE.load(Ordering::Relaxed) {
        return false;
    }
    let hb = HEARTBEAT_MS.load(Ordering::Relaxed);
    if now_ms().saturating_sub(hb) <= WATCHDOG_MS {
        return true;
    }
    // Fail open: the owner stopped heartbeating.
    SWALLOW_MOUSE.store(false, Ordering::Relaxed);
    WATCHDOG_TRIPPED.store(true, Ordering::Relaxed);
    false
}

#[cfg(test)]
mod tests {
    use super::{INJECT_MAGIC, PROBE_MAGIC};

    #[test]
    fn extra_info_magics_survive_win32k_32bit_truncation() {
        assert_ne!(INJECT_MAGIC, 0);
        assert_ne!(PROBE_MAGIC, 0);
        assert_ne!(INJECT_MAGIC, PROBE_MAGIC);
        // Must survive both zero-extension (ULONG -> ULONG_PTR) and
        // sign-extension (LONG -> LONG_PTR) through win32k MOUSE_INPUT_DATA.
        assert_eq!((INJECT_MAGIC as u32) as usize, INJECT_MAGIC);
        assert_eq!((INJECT_MAGIC as i32 as isize) as usize, INJECT_MAGIC);
        assert_eq!((PROBE_MAGIC as u32) as usize, PROBE_MAGIC);
        assert_eq!((PROBE_MAGIC as i32 as isize) as usize, PROBE_MAGIC);
    }
}
