//! Shared lock-free state for the input callbacks.
//!
//! The `WH_KEYBOARD_LL` / `WH_MOUSE_LL` procs are plain `extern "system"`
//! functions with no context pointer, so the state they read is
//! process-global — atomics only, no locks, no allocation, no I/O (I4).
//! [`SharedState`] holds the swallow flag, the engine heartbeat the
//! watchdog checks (I1), the configured hotkeys, the held-modifier
//! counters used for hotkey matching, and the liveness-probe flags.
//!
//! Low-level hooks are process-global by nature, so at most one
//! [`crate::WinInputCapture`] may be active at a time; [`STATE`] is the
//! instance the real callbacks use while tests construct their own
//! `SharedState`s.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use yoink_layout::PxPoint;
use yoink_platform::{CaptureConfig, CaptureEvent, CaptureMode, Hotkey};

use super::blend::{HookMove, RawReport};
use super::hotkey;
use super::order::Queued;
use super::ringbuf::Ring;
use super::watchdog::swallow_permitted;

/// `dwExtraInfo` marker on every event this process injects (probes
/// excepted): the callbacks drop events carrying it — but only when the
/// `LLMHF_INJECTED`/`LLKHF_INJECTED` flag is also set, so an unrelated
/// injector that happens to set the same `dwExtraInfo` still counts as
/// real input (the macro-tool edge case).
///
/// Must fit in 31 positive bits: `win32k` truncates `dwExtraInfo`
/// through 32-bit `ULONG` `ExtraInformation` in kernel
/// `MOUSE_INPUT_DATA`/`KEYBOARD_INPUT_DATA`, and the sign bit must stay
/// clear (ADR 0001 decision 2).
pub const INJECT_MAGIC: usize = 0x594E_4B31; // "YNK1"

/// `dwExtraInfo` marker for the mouse-hook liveness probe (31-bit safe).
pub const PROBE_MAGIC: usize = 0x594E_4B32; // "YNK2"

/// `dwExtraInfo` marker for the keyboard-hook liveness probe (31-bit
/// safe). The probe covers both hooks: a removed `WH_KEYBOARD_LL` while
/// the mouse hook lives would silently kill the panic hotkey (I2).
pub const PROBE_KEY_MAGIC: usize = 0x594E_4B33; // "YNK3"

/// What Windows writes into the upper three bytes of `dwExtraInfo` when it turns a
/// finger or a pen into a mouse.
const TOUCH: usize = 0xFF51_5700;

/// Whether a mouse event comes from a finger or a pen. Those tell a place, and not how
/// far a hand has moved.
pub const fn is_touch(extra_info: usize) -> bool {
    extra_info & 0xFFFF_FF00 == TOUCH
}

/// Fail-open bound (I1): swallowing stops when the heartbeat is this
/// stale.
pub const WATCHDOG_MS: u64 = 2_000;
/// How often the input thread injects the two liveness probes.
pub const PROBE_INTERVAL_MS: u64 = 1_000;
/// Missed probes on either hook that trigger a reinstall of both.
pub const PROBE_MISSES_MAX: u32 = 3;
/// How long a probe round stays open for the callbacks to consume it.
pub const PROBE_WINDOW_MS: u64 = 250;
/// Gap between pump-loop iterations that counts as a pump stall — the
/// same probe path runs afterwards.
pub const PUMP_STALL_MS: u64 = 1_500;

/// Consecutive `ProbeVerdict::Rehook` rounds after which probing stops:
/// a probe an absent hook cannot consume leaks into the foreground
/// app, so a capture whose hooks refuse to reinstall fails open and
/// stays quiet until an explicit `MSG_REHOOK` retry.
pub const REHOOK_GIVE_UP: u32 = 10;

/// Packs a [`Hotkey`] into one `u64` so the callback can load it as a
/// single atomic: vk in the low 16 bits, then one bit per modifier.
pub const fn pack_hotkey(hotkey: Hotkey) -> u64 {
    let mut packed = hotkey.vk as u64;
    if hotkey.ctrl {
        packed |= 1 << 16;
    }
    if hotkey.alt {
        packed |= 1 << 17;
    }
    if hotkey.shift {
        packed |= 1 << 18;
    }
    if hotkey.win {
        packed |= 1 << 19;
    }
    packed
}

/// The inverse of [`pack_hotkey`].
pub const fn unpack_hotkey(packed: u64) -> Hotkey {
    Hotkey {
        ctrl: packed & (1 << 16) != 0,
        alt: packed & (1 << 17) != 0,
        shift: packed & (1 << 18) != 0,
        win: packed & (1 << 19) != 0,
        vk: (packed & 0xffff) as u16,
    }
}

/// True only when the event was flagged injected *and* carries our
/// [`INJECT_MAGIC`]: both conditions are required to skip an event as
/// self-injection — either alone is someone else's input (I-spec edge
/// case: a macro tool reusing the magic without the flag, or any other
/// injector's events, pass through as real input).
#[inline]
pub const fn is_self_injection(injected: bool, extra_info: usize) -> bool {
    injected && extra_info == INJECT_MAGIC
}

/// Whether Windows made this key event up. It adds a left Ctrl to AltGr
/// and lets go of Shift around number pad keys, and marks both with this
/// bit in the scan code. They carry no tag even when Yoink's own input
/// caused them, so they must not count as someone's hand; and they need
/// not travel, since the other PC's Windows adds its own.
#[inline]
pub const fn is_made_up(scan_code: u32) -> bool {
    scan_code & 0x200 != 0
}

/// Shorter jumps are not watched: a late report does little harm there,
/// and a quick hand could cover the distance itself.
pub const JUMP_MIN_PX: i64 = 200;
/// A report from before a jump turns up within this time.
const JUMP_LATE_MS: u64 = 100;
/// After this long, one report from the new place ends the watch.
const JUMP_SETTLED_MS: u64 = 8;

/// The distance between two points along the longer axis.
pub fn apart(a: PxPoint, b: PxPoint) -> i64 {
    let along = |a: i32, b: i32| (i64::from(a) - i64::from(b)).abs();
    along(a.x, b.x).max(along(a.y, b.y))
}

const fn pack_point(p: PxPoint) -> u64 {
    (p.x as u32 as u64) << 32 | p.y as u32 as u64
}

const fn unpack_point(packed: u64) -> PxPoint {
    PxPoint {
        x: (packed >> 32) as u32 as i32,
        y: packed as u32 as i32,
    }
}

/// The state the callbacks read and the owner writes. All fields are
/// atomics; methods never lock, allocate or block.
#[derive(Debug)]
pub struct SharedState {
    /// When set, the hook callbacks swallow events (return nonzero).
    swallow: AtomicBool,
    /// Last engine heartbeat in [`now_ms`] units (I1).
    heartbeat_ms: AtomicU64,
    /// Set by [`SharedState::fail_open`]; the drain thread emits
    /// [`CaptureEvent::WatchdogTripped`] on its rising edge.
    watchdog_tripped: AtomicBool,
    /// The configured hotkeys, packed by [`pack_hotkey`]: panic,
    /// lock-cursor and send-window.
    hotkeys: [AtomicU64; 3],
    /// One held flag per modifier vk (`hotkey::modifier_index`) —
    /// tracked by the keyboard callback so hotkey chords match even
    /// while the engine is unreachable. Set semantics: a repeated
    /// key-down writes `true` again rather than bumping a count, so
    /// auto-repeat can never wedge a modifier.
    mod_held: [AtomicBool; hotkey::MOD_HELD_LEN],
    /// The vk whose hotkey chord last fired, or `0` — a repeated down
    /// of that vk is swallowed without re-firing, so key auto-repeat
    /// cannot queue duplicate `PanicHotkey`/`LockCursorToggled` events.
    hotkey_latch: AtomicU16,
    /// The mouse callback ran since the last probe round.
    probe_mouse_seen: AtomicBool,
    /// The keyboard callback ran since the last probe round.
    probe_key_seen: AtomicBool,
    /// The cursor's last long jump on Yoink's order: from, to (packed)
    /// and when, `0` once it has settled.
    jump_from: AtomicU64,
    jump_to: AtomicU64,
    jump_ms: AtomicU64,
    /// The hidden cursor rests in the middle of a screen, so the hook
    /// sees every movement in full.
    parked: AtomicBool,
    /// The number of the last movement of the parked cursor.
    hook_moves: AtomicU32,
    /// Escape is for Yoink alone.
    escape: AtomicBool,
    /// It went down while it was.
    escape_down: AtomicBool,
    /// While the mouse is lent (ADR 0024): [`LENT`], and how many events were kept
    /// from all programs since then. Otherwise 0.
    lent: AtomicU64,
}

/// See [`SharedState::lent`].
const LENT: u64 = 1 << 63;

impl SharedState {
    /// A state block with all hotkeys at their defaults.
    pub const fn new() -> Self {
        Self {
            swallow: AtomicBool::new(false),
            heartbeat_ms: AtomicU64::new(0),
            watchdog_tripped: AtomicBool::new(false),
            hotkeys: [
                AtomicU64::new(pack_hotkey(Hotkey::DEFAULT_PANIC)),
                AtomicU64::new(pack_hotkey(Hotkey::DEFAULT_LOCK_CURSOR)),
                AtomicU64::new(pack_hotkey(Hotkey::DEFAULT_SEND_WINDOW)),
            ],
            mod_held: [const { AtomicBool::new(false) }; hotkey::MOD_HELD_LEN],
            hotkey_latch: AtomicU16::new(0),
            probe_mouse_seen: AtomicBool::new(false),
            probe_key_seen: AtomicBool::new(false),
            jump_from: AtomicU64::new(0),
            jump_to: AtomicU64::new(0),
            jump_ms: AtomicU64::new(0),
            parked: AtomicBool::new(false),
            hook_moves: AtomicU32::new(0),
            escape: AtomicBool::new(false),
            escape_down: AtomicBool::new(false),
            lent: AtomicU64::new(0),
        }
    }

    /// See `InputCapture::lend`.
    pub fn lend(&self) {
        let (none, seq) = (0, Ordering::SeqCst);
        let _ = self.lent.compare_exchange(none, LENT, seq, seq);
    }

    /// See `InputCapture::end_lending`. The hook decides alone whether an event is
    /// kept, so the count and the end of it are one step: nothing overtakes
    /// anything.
    pub fn end_lending(&self, done: u64) -> bool {
        let seq = Ordering::SeqCst;
        let ended = self.lent.compare_exchange(LENT | done, 0, seq, seq);
        matches!(ended, Ok(_) | Err(0))
    }

    /// Whether the mouse is lent.
    pub fn is_lent(&self) -> bool {
        self.lent.load(Ordering::SeqCst) != 0
    }

    /// Whether this event of this PC's own user is kept from all programs, as the
    /// mouse is lent. It `counts` unless it may get lost, like a movement. Nothing is
    /// kept while the engine hangs (I1).
    pub fn keeps(&self, counts: bool, now_ms: u64) -> bool {
        if !self.is_lent() {
            return false;
        }
        if !swallow_permitted(self.heartbeat_ms(), now_ms, WATCHDOG_MS) {
            self.fail_open();
            return false;
        }
        let seq = Ordering::SeqCst;
        let mut lent = self.lent.load(seq);
        while lent != 0 {
            let more = lent + u64::from(counts);
            match self.lent.compare_exchange_weak(lent, more, seq, seq) {
                Ok(_) => return true,
                Err(now) => lent = now,
            }
        }
        false
    }

    /// Whether Escape reaches no program from now on.
    pub fn keep_escape(&self, on: bool) {
        self.escape.store(on, Ordering::SeqCst);
    }

    /// Whether this press or release of Escape is for Yoink alone: a release
    /// follows its press. No press is while the engine hangs (I1).
    pub fn keeps_escape(&self, down: bool, now_ms: u64) -> bool {
        if down {
            let alive = swallow_permitted(self.heartbeat_ms(), now_ms, WATCHDOG_MS);
            let keep = alive && self.escape.load(Ordering::SeqCst);
            self.escape_down.store(keep, Ordering::SeqCst);
            keep
        } else {
            self.escape_down.swap(false, Ordering::SeqCst)
        }
    }

    /// The number for the movement the hook sees now, whether or not it goes
    /// anywhere. Called before Windows writes the raw report on it.
    pub fn next_hook_move(&self) -> u32 {
        self.hook_moves
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    /// The number of the last movement the hook has seen.
    pub fn last_hook_move(&self) -> u32 {
        self.hook_moves.load(Ordering::Acquire)
    }

    /// Whether what the hook sees is the hand and nothing but the hand.
    pub fn parked(&self) -> bool {
        self.parked.load(Ordering::Relaxed)
    }

    /// The hidden cursor was parked, or is no longer.
    pub fn set_parked(&self, parked: bool) {
        self.parked.store(parked, Ordering::Relaxed);
    }

    /// Yoink is about to move the cursor from one place to another.
    pub fn note_jump(&self, from: PxPoint, to: PxPoint, now_ms: u64) {
        if apart(from, to) >= JUMP_MIN_PX {
            self.jump_from.store(pack_point(from), Ordering::Relaxed);
            self.jump_to.store(pack_point(to), Ordering::Relaxed);
            self.jump_ms.store(now_ms.max(1), Ordering::Release);
        }
    }

    /// Whether a mouse move to `at` was worked out before the last jump.
    ///
    /// Windows adds a movement to the cursor's position first and asks
    /// the hook afterwards. When Yoink moves the cursor in between, that
    /// report still tells the old place and, let through, takes the
    /// cursor back there.
    pub fn predates_jump(&self, at: PxPoint, now_ms: u64) -> bool {
        let jumped = self.jump_ms.load(Ordering::Acquire);
        if jumped == 0 {
            return false;
        }
        let from = unpack_point(self.jump_from.load(Ordering::Relaxed));
        let to = unpack_point(self.jump_to.load(Ordering::Relaxed));
        let age = now_ms.saturating_sub(jumped);
        if age <= JUMP_LATE_MS && apart(at, from) < apart(at, to) {
            return true;
        }
        if age >= JUMP_SETTLED_MS {
            // Reports come from the new place now: the user may go
            // anywhere, however fast.
            let _ = self
                .jump_ms
                .compare_exchange(jumped, 0, Ordering::AcqRel, Ordering::Relaxed);
        }
        false
    }

    /// Whether the callbacks currently swallow (I1 checks freshness on
    /// top of this via [`super::watchdog::gate_swallow`]).
    pub fn swallowing(&self) -> bool {
        self.swallow.load(Ordering::SeqCst)
    }

    /// Applies a [`CaptureMode`].
    pub fn set_mode(&self, mode: CaptureMode) {
        self.swallow
            .store(mode == CaptureMode::Swallow, Ordering::SeqCst);
    }

    /// Clears `SWALLOW` only — what the panic hotkey does in-callback
    /// (I2): local control returns at once without flagging a watchdog
    /// trip.
    pub fn clear_swallow(&self) {
        self.swallow.store(false, Ordering::SeqCst);
        self.lent.store(0, Ordering::SeqCst);
    }

    /// Fail open (I1/I4): stop swallowing and flag the watchdog so the
    /// drain thread emits [`CaptureEvent::WatchdogTripped`]. Called when
    /// the heartbeat is stale and when a non-droppable event cannot be
    /// queued — a session must never silently lose a key or button.
    pub fn fail_open(&self) {
        self.swallow.store(false, Ordering::SeqCst);
        self.lent.store(0, Ordering::SeqCst);
        self.watchdog_tripped.store(true, Ordering::SeqCst);
    }

    /// The vk whose hotkey chord is currently latched (`0` = none).
    pub fn hotkey_latch(&self) -> u16 {
        self.hotkey_latch.load(Ordering::SeqCst)
    }

    /// Latches/unlatches the fired hotkey's vk. Called by the keyboard
    /// callback on the first chord-down and on that vk's key-up.
    pub fn latch_hotkey(&self, vk: u16) {
        self.hotkey_latch.store(vk, Ordering::SeqCst);
    }

    /// Whether the watchdog has flagged a trip since the last
    /// [`SharedState::reset`].
    pub fn watchdog_tripped(&self) -> bool {
        self.watchdog_tripped.load(Ordering::SeqCst)
    }

    /// Writes one engine-liveness beat (I1).
    pub fn beat(&self, now_ms: u64) {
        self.heartbeat_ms.store(now_ms, Ordering::SeqCst);
    }

    /// The last heartbeat timestamp in [`now_ms`] units.
    pub fn heartbeat_ms(&self) -> u64 {
        self.heartbeat_ms.load(Ordering::SeqCst)
    }

    /// The currently configured hotkeys.
    pub fn hotkeys(&self) -> CaptureConfig {
        let [panic_hotkey, lock_cursor_hotkey, send_window_hotkey] =
            [0, 1, 2].map(|n| unpack_hotkey(self.hotkeys[n].load(Ordering::SeqCst)));
        CaptureConfig {
            panic_hotkey,
            lock_cursor_hotkey,
            send_window_hotkey,
        }
    }

    /// Replaces the matched hotkeys; callable while capture runs.
    pub fn set_hotkeys(&self, config: CaptureConfig) {
        let all = [
            config.panic_hotkey,
            config.lock_cursor_hotkey,
            config.send_window_hotkey,
        ];
        for (place, hotkey) in self.hotkeys.iter().zip(all) {
            place.store(pack_hotkey(hotkey), Ordering::SeqCst);
        }
    }

    /// Tracks a key transition's effect on the held-modifier set — the
    /// callback's half of hotkey matching. Writes are idempotent: a held
    /// key's auto-repeated downs stay one "held", and a missed down at
    /// worst leaves a modifier held until its next press.
    pub fn note_key(&self, vk: u16, down: bool) {
        if let Some(index) = hotkey::modifier_index(vk) {
            self.mod_held[index].store(down, Ordering::Relaxed);
        }
    }

    /// Clears the held-modifier set and the hotkey latch: see
    /// `InputCapture::forget_held`.
    pub fn forget_held(&self) {
        for held in &self.mod_held {
            held.store(false, Ordering::Relaxed);
        }
        self.hotkey_latch.store(0, Ordering::SeqCst);
    }

    /// The held-modifier bitmask [`hotkey::classify`] matches against.
    /// A group's bit is set while *any* of its vks is held (see
    /// [`hotkey::modifier_index`] for the slot ranges).
    pub fn held_mask(&self) -> u8 {
        let held = &self.mod_held;
        let any_held = |from: usize, to: usize| (from..to).any(|i| held[i].load(Ordering::Relaxed));
        let mut mask = 0u8;
        if any_held(0, 3) {
            mask |= hotkey::HELD_CTRL;
        }
        if any_held(3, 6) {
            mask |= hotkey::HELD_ALT;
        }
        if any_held(6, 9) {
            mask |= hotkey::HELD_SHIFT;
        }
        if any_held(9, hotkey::MOD_HELD_LEN) {
            mask |= hotkey::HELD_WIN;
        }
        mask
    }

    /// The flag the mouse callback sets whenever it runs, for its probe
    /// or for real input: either shows that the hook works.
    pub fn probe_mouse_seen(&self) -> &AtomicBool {
        &self.probe_mouse_seen
    }

    /// The same for the keyboard callback.
    pub fn probe_key_seen(&self) -> &AtomicBool {
        &self.probe_key_seen
    }

    /// Returns capture to a clean `Observe` baseline; runs on `stop` so
    /// a later `start` never inherits a stuck swallow or trip. The
    /// heartbeat is deliberately *not* cleared: `start()` re-seeds it
    /// with a fresh beat before hooks come up.
    pub fn reset(&self) {
        self.swallow.store(false, Ordering::SeqCst);
        self.lent.store(0, Ordering::SeqCst);
        self.watchdog_tripped.store(false, Ordering::SeqCst);
        self.probe_mouse_seen.store(false, Ordering::SeqCst);
        self.probe_key_seen.store(false, Ordering::SeqCst);
        self.hotkey_latch.store(0, Ordering::SeqCst);
        self.escape.store(false, Ordering::SeqCst);
        self.escape_down.store(false, Ordering::SeqCst);
        for cell in &self.mod_held {
            cell.store(false, Ordering::Relaxed);
        }
    }
}

/// The instance the real callbacks use; see the module docs.
pub static STATE: SharedState = SharedState::new();

/// Droppable absolute positions from the mouse hook (latest-wins).
/// Producer: the hook thread; consumer: the drain thread.
pub static MOTION_RING: Ring<Queued> = Ring::new();

/// Droppable relative deltas from the raw-input sink (latest-wins).
/// Producer: the raw thread; consumer: the drain thread.
pub static RAW_MOTION_RING: Ring<RawReport> = Ring::new();

/// Movements of the parked cursor in pixels, as the mouse hook sees them
/// (see `blend.rs`). Producer: the hook thread; consumer: the drain
/// thread.
pub static HOOK_DELTA_RING: Ring<HookMove> = Ring::new();

/// Non-droppable keys, buttons, wheel and control events. Producer:
/// the hook thread (callbacks and control events alike); consumer: the
/// drain thread. Overflow fails open via [`SharedState::fail_open`].
pub static EVENT_RING: Ring<Queued> = Ring::new();

/// Queues `event` on the non-droppable `ring`; on overflow fails open —
/// clears `SWALLOW` and flags the watchdog — rather than silently losing
/// a key, button or control event. Returns whether the event landed.
pub fn queue_event(ring: &Ring<Queued>, state: &SharedState, event: CaptureEvent) -> bool {
    let after = state.last_hook_move();
    if ring.try_push(Queued { after, event }) {
        true
    } else {
        state.fail_open();
        false
    }
}

static START: OnceLock<Instant> = OnceLock::new();

/// Milliseconds on a monotonic clock anchored at the first call — the
/// unit of `HEARTBEAT_MS` and the pump's stall timings (one QPC read;
/// callable from inside the callbacks).
pub fn now_ms() -> u64 {
    START
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn self_magic_and_injected_flag_both_required_to_skip() {
        // Our own injection: injected flag AND magic — skipped.
        assert!(is_self_injection(true, INJECT_MAGIC));
        // Another injector's event (flagged, different magic): real input.
        assert!(!is_self_injection(true, 0xDEAD));
        assert!(!is_self_injection(true, 0));
        // A macro tool reusing our magic but not flagged injected:
        // real input (the spec's edge case).
        assert!(!is_self_injection(false, INJECT_MAGIC));
        assert!(!is_self_injection(false, 0));
        // The probe magics are never self-injections on this check —
        // they get their own handling.
        assert!(!is_self_injection(false, PROBE_MAGIC));
        assert!(!is_self_injection(false, PROBE_KEY_MAGIC));
    }

    /// Nothing overtakes what was kept: lending ends only if no more was kept than has
    /// been done again.
    #[test]
    fn lending_ends_when_all_is_done_again() {
        let state = SharedState::new();
        state.beat(10_000);
        assert!(!state.keeps(true, 10_000) && state.end_lending(0));
        state.lend();
        assert!(state.keeps(true, 10_100));
        assert!(state.keeps(false, 10_100), "a movement, which may get lost");
        assert!(!state.end_lending(0) && state.is_lent());
        // Lent already, so it does not begin anew.
        state.lend();
        assert!(state.keeps(true, 10_200) && !state.end_lending(1));
        assert!(state.end_lending(2));
        assert!(!state.is_lent() && !state.keeps(true, 10_200));
    }

    /// I1 and I2: neither an engine that hangs nor the panic hotkey waits for anything.
    #[test]
    fn nothing_is_kept_without_the_engine() {
        let state = SharedState::new();
        state.beat(10_000);
        state.lend();
        assert!(state.keeps(true, 10_000 + WATCHDOG_MS - 1));
        assert!(!state.keeps(true, 10_000 + WATCHDOG_MS));
        assert!(state.watchdog_tripped() && !state.is_lent());
        assert!(state.end_lending(7), "there is nothing to end");

        state.lend();
        state.clear_swallow();
        assert!(!state.is_lent());
    }

    /// The last byte says which finger, and whether it is a pen.
    #[test]
    fn a_finger_is_no_mouse() {
        assert!(is_touch(0xFF51_5700) && is_touch(0xFF51_5780) && is_touch(0xFF51_5783));
        assert!(!is_touch(0) && !is_touch(INJECT_MAGIC) && !is_touch(0xFF51_5800));
    }

    /// Scan codes as Windows 11 reports them with an AltGr layout.
    #[test]
    fn keys_windows_makes_up_are_told_apart() {
        // The Ctrl that comes with AltGr, and the Shift released around
        // number pad keys while Num Lock is on.
        assert!(is_made_up(0x21D));
        assert!(is_made_up(0x22A));
        assert!(is_made_up(0x236));
        // Left Ctrl, right Alt, left and right Shift, a letter.
        for scan in [0x1D, 0x38, 0x2A, 0x36, 0x1E] {
            assert!(!is_made_up(scan), "{scan:#x}");
        }
    }

    fn at(x: i32, y: i32) -> PxPoint {
        PxPoint { x, y }
    }

    /// Coming home: parked in the middle, put to the right edge, and one
    /// movement was already on its way (measured: the cursor stayed in the
    /// middle after 3 to 13 of 100 crossings).
    #[test]
    fn a_move_from_before_a_jump_does_not_undo_it() {
        let state = SharedState::new();
        assert!(!state.predates_jump(at(1280, 764), 500));
        state.note_jump(at(1280, 764), at(2559, 800), 1_000);
        assert!(state.predates_jump(at(1272, 764), 1_000));
        // The jump's own report, then the hand going on, and still a late
        // one.
        assert!(!state.predates_jump(at(2559, 800), 1_001));
        assert!(state.predates_jump(at(1264, 764), 1_002));
        assert!(!state.predates_jump(at(2540, 801), 1_004));
        // Settled: the hand may race back to the middle.
        assert!(!state.predates_jump(at(2400, 801), 1_010));
        assert!(!state.predates_jump(at(1300, 770), 1_030));
    }

    #[test]
    fn a_jump_is_watched_for_a_moment_only() {
        let state = SharedState::new();
        // Negative coordinates: a monitor to the left of the primary one.
        state.note_jump(at(-1500, -20), at(1919, 500), 1_000);
        assert!(state.predates_jump(at(-1490, -25), 1_100));
        assert!(!state.predates_jump(at(-1490, -25), 1_101));
        // Too short to matter.
        state.note_jump(at(100, 100), at(180, 100), 2_000);
        assert!(!state.predates_jump(at(101, 100), 2_000));
    }

    #[test]
    fn thirty_one_bit_magics() {
        for magic in [INJECT_MAGIC, PROBE_MAGIC, PROBE_KEY_MAGIC] {
            assert_ne!(magic, 0);
            // win32k truncates dwExtraInfo through a 32-bit ULONG: the
            // value must survive both zero-extension (ULONG -> ULONG_PTR)
            // and sign-extension (LONG -> LONG_PTR) — so all magics are
            // positive 31-bit values.
            assert!(magic <= 0x7FFF_FFFF);
            assert_eq!((magic as u32) as usize, magic);
            assert_eq!((magic as i32 as isize) as usize, magic);
        }
        assert_ne!(INJECT_MAGIC, PROBE_MAGIC);
        assert_ne!(INJECT_MAGIC, PROBE_KEY_MAGIC);
        assert_ne!(PROBE_MAGIC, PROBE_KEY_MAGIC);
    }

    #[test]
    fn hotkey_pack_roundtrip() {
        for hotkey in [Hotkey::DEFAULT_PANIC, Hotkey::DEFAULT_LOCK_CURSOR] {
            assert_eq!(unpack_hotkey(pack_hotkey(hotkey)), hotkey);
        }
        let packed = pack_hotkey(Hotkey {
            ctrl: false,
            alt: true,
            shift: false,
            win: true,
            vk: 0x2E,
        });
        assert_eq!(unpack_hotkey(packed).vk, 0x2E);
        assert!(!unpack_hotkey(packed).ctrl);
        assert!(unpack_hotkey(packed).alt);
        assert!(unpack_hotkey(packed).win);
    }

    #[test]
    fn a_release_of_escape_follows_its_press() {
        let state = SharedState::new();
        state.beat(1_000);
        let keeps = |down| state.keeps_escape(down, 1_100);
        assert!(!keeps(true) && !keeps(false));
        state.keep_escape(true);
        assert!(keeps(true));
        // The press has ended the drag, and with it the need for it.
        state.keep_escape(false);
        assert!(keeps(false));
        assert!(!keeps(true) && !keeps(false));
    }

    /// I1: an engine that hangs cannot keep a key from the user.
    #[test]
    fn escape_comes_back_when_the_engine_hangs() {
        let state = SharedState::new();
        state.beat(1_000);
        state.keep_escape(true);
        let late = 1_000 + WATCHDOG_MS;
        assert!(state.keeps_escape(true, late - 1));
        // The release of a press that nobody saw is not for others either.
        assert!(state.keeps_escape(false, late + 5_000));
        assert!(!state.keeps_escape(true, late + 5_000));
        assert!(!state.keeps_escape(false, late + 5_000));
    }

    #[test]
    fn fail_open_clears_swallow_and_flags_trip() {
        let state = SharedState::new();
        state.set_mode(CaptureMode::Swallow);
        state.fail_open();
        assert!(!state.swallowing());
        assert!(state.watchdog_tripped());
        state.reset();
        assert!(!state.watchdog_tripped());
    }
}
