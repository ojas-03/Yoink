//! `WH_KEYBOARD_LL` + `WH_MOUSE_LL` on a dedicated input thread with
//! its own message pump.
//!
//! Rules inside the callbacks (I4/I5): no locks, no allocation, no I/O
//! — atomics and `Copy` pushes onto the SPSC rings only — and
//! `catch_unwind` wraps every proc so nothing unwinds into Windows.
//!
//! Beyond the callbacks the pump also owns hook health (§1.3): every
//! `PROBE_INTERVAL_MS` it injects a magic-tagged probe for each hook
//! that no real input has reached meanwhile, and
//! `PROBE_MISSES_MAX` misses on either hook reinstalls both. A
//! `MsgWaitForMultipleObjects` wait bounds each loop turn, and a gap
//! over `PUMP_STALL_MS` between turns counts as a pump stall and runs
//! the same probe path.

use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, SendInput,
    VIRTUAL_KEY, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetCursorPos, GetSystemMetrics, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, MsgWaitForMultipleObjects,
    PM_NOREMOVE, PM_REMOVE, PeekMessageW, PostThreadMessageW, QS_ALLINPUT, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_USER, WM_XBUTTONDOWN,
    WM_XBUTTONUP,
};

use yoink_layout::PxPoint;
use yoink_platform::{CaptureEvent, InputEvent, MouseButton};

use super::blend::HookMove;
use super::hotkey::{self, Matched};
use super::order::Queued;
use super::probe::{ProbeState, ProbeVerdict};
use super::state::{
    self, EVENT_RING, HOOK_DELTA_RING, MOTION_RING, PROBE_INTERVAL_MS, PROBE_KEY_MAGIC,
    PROBE_MAGIC, PROBE_WINDOW_MS, PUMP_STALL_MS, REHOOK_GIVE_UP, STATE,
};
use super::watchdog::gate_swallow;

/// Thread message: uninstall and reinstall both low-level hooks
/// (external trigger for the same path a missed-probe verdict takes).
pub(crate) const MSG_REHOOK: u32 = WM_USER + 1;

/// Upper bound of one pump-loop turn; keeps the probe scheduler and the
/// stall check responsive without busy-waiting.
const PUMP_SLICE_MS: u32 = 50;

/// An unassigned virtual-key code (`VK_ICO_*`/OEM-reserved range) the
/// keyboard probe uses: unassigned, so the probe is meaningless even if
/// it ever escaped the callback, and the paired down+up leaves nothing
/// held.
const PROBE_VK: u16 = 0xE8;

/// XBUTTON id (`mouseData` low word) -> [`MouseButton`].
fn xbutton(id: u32) -> Option<MouseButton> {
    match id {
        1 => Some(MouseButton::X1),
        2 => Some(MouseButton::X2),
        _ => None,
    }
}

/// Owns the input thread. Stopping posts `WM_QUIT` and joins; hooks are
/// always removed before the thread exits (I10).
#[derive(Debug)]
pub struct HookThread {
    /// Win32 id of the input thread.
    pub tid: u32,
    handle: JoinHandle<()>,
}

impl HookThread {
    /// Posts `WM_QUIT` and joins — always called on the way out (I10).
    pub fn stop(self) {
        // SAFETY: `tid` is a live thread id owned by this guard; if the
        // thread already exited the post fails harmlessly.
        let _ = unsafe { PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
        let _ = self.handle.join();
    }
}

/// Spawn the input thread, install both LL hooks, return once ready.
/// `Err` carries `GetLastError` — nothing stays installed on failure.
pub fn spawn() -> Result<HookThread, u32> {
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("yoink-input".to_string())
        .spawn(move || run(tx))
        .map_err(|e| e.raw_os_error().unwrap_or(0) as u32)?;
    // Two messages per thread: its tid (sent before hooks install) and
    // then the install result — a stalled install can still be stopped
    // because the tid is already known.
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(tid)) => match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(_)) => Ok(HookThread { tid, handle }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Alive but stalled mid-install: order it out before an
                // orphaned hook can come up, then reap it.
                // SAFETY: `tid` was reported by the thread itself; the
                // queue exists because the tid was sent after it.
                let _ = unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
                let _ = handle.join();
                Err(0)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                Err(0)
            }
        },
        // The thread died before reporting a tid (Disconnected), or
        // never reached the send within 5 s (Timeout — no tid is
        // known, so the handle is left detached rather than blocking
        // forever on join; it cannot have installed anything yet).
        Ok(Err(e)) => {
            let _ = handle.join();
            Err(e)
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            Err(0)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => Err(0),
    }
}

fn run(ready: mpsc::Sender<Result<u32, u32>>) {
    let mut msg = MSG::default();
    // SAFETY: `msg` is a live, writable MSG; the peek only forces the
    // thread message queue into existence so PostThreadMessageW
    // addressed to us cannot fail.
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let tid = unsafe { GetCurrentThreadId() };
    // The tid goes out first so a stalled install can still be
    // WM_QUIT'd by the spawner.
    let _ = ready.send(Ok(tid));

    // For LL hooks hmod is NULL and dwThreadId 0; the callbacks run on
    // *this* thread while it pumps messages.
    let mut kbd_hook = install_keyboard_hook();
    let mut mouse_hook = install_mouse_hook();
    if kbd_hook.is_none() || mouse_hook.is_none() {
        // I10: remove whichever hook succeeded on partial failure.
        if let Some(h) = kbd_hook.take() {
            // SAFETY: `h` is a live hook this thread installed.
            let _ = unsafe { UnhookWindowsHookEx(h) };
        }
        if let Some(h) = mouse_hook.take() {
            // SAFETY: as above.
            let _ = unsafe { UnhookWindowsHookEx(h) };
        }
        // SAFETY: `GetLastError` only reads thread-local state.
        let code = unsafe { GetLastError() };
        let _ = ready.send(Err(code.0));
        return;
    }
    let _ = ready.send(Ok(tid));

    let mut probes = ProbeState::new();
    let mut probe_deadline = 0u64;
    let mut last_probe = state::now_ms();
    let mut last_turn = state::now_ms();
    // Consecutive rehook verdicts: a probe a dead hook cannot consume
    // lands in the foreground app, so probing gives up after
    // REHOOK_GIVE_UP rounds and fails open until MSG_REHOOK retries.
    let mut rehook_misses = 0u32;
    let mut quit = false;

    while !quit {
        // SAFETY: no handles to wait on — the timeout bounds the turn;
        // any queued input wakes it.
        let _ = unsafe { MsgWaitForMultipleObjects(None, false, PUMP_SLICE_MS, QS_ALLINPUT) };
        let now = state::now_ms();

        // Pump-stall check: a gap over PUMP_STALL_MS between turns means
        // the OS may have dropped the hooks for starvation — run the
        // same probe/rehook path.
        if now.saturating_sub(last_turn) > PUMP_STALL_MS
            && !probes.pending()
            && rehook_misses < REHOOK_GIVE_UP
        {
            start_probe_cycle(&mut probes, &mut probe_deadline, now, true);
        }
        last_turn = now;

        // Drain queued messages; the LL callbacks run inside this pump.
        // SAFETY: `msg` is a live, writable MSG.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                quit = true;
                break;
            }
            if msg.hwnd == HWND::default() && msg.message == MSG_REHOOK {
                reinstall(&mut kbd_hook, &mut mouse_hook);
                probes.reset();
                rehook_misses = 0;
                state::queue_event(&EVENT_RING, &STATE, CaptureEvent::HookReinstalled);
                continue;
            }
            // SAFETY: `msg` was just filled in by `PeekMessageW`.
            unsafe {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }

        // Close a finished probe round.
        if probes.pending() && now >= probe_deadline {
            let mouse_seen = STATE.probe_mouse_seen().swap(false, Ordering::SeqCst);
            let key_seen = STATE.probe_key_seen().swap(false, Ordering::SeqCst);
            match probes.evaluate(mouse_seen, key_seen) {
                ProbeVerdict::Rehook => {
                    rehook_misses += 1;
                    reinstall(&mut kbd_hook, &mut mouse_hook);
                    probes.reset();
                    state::queue_event(&EVENT_RING, &STATE, CaptureEvent::HookReinstalled);
                    if rehook_misses >= REHOOK_GIVE_UP {
                        // The hooks refuse to come back and every probe
                        // leaks into the foreground app: stop probing
                        // and fail the session open (I4).
                        STATE.fail_open();
                    }
                }
                ProbeVerdict::Healthy => rehook_misses = 0,
            }
        }

        // Schedule the next probe round.
        if !probes.pending()
            && rehook_misses < REHOOK_GIVE_UP
            && now.saturating_sub(last_probe) >= PROBE_INTERVAL_MS
        {
            last_probe = now;
            if start_probe_cycle(&mut probes, &mut probe_deadline, now, false) {
                rehook_misses = 0;
            }
        }
    }

    // I10: never leave a hook installed.
    if let Some(h) = kbd_hook.take() {
        // SAFETY: `h` is a live hook this thread installed.
        let _ = unsafe { UnhookWindowsHookEx(h) };
    }
    if let Some(h) = mouse_hook.take() {
        // SAFETY: as above.
        let _ = unsafe { UnhookWindowsHookEx(h) };
    }
}

fn install_keyboard_hook() -> Option<HHOOK> {
    // SAFETY: `kbd_proc` matches `HOOKPROC`; for LL hooks hmod must be
    // NULL and dwThreadId 0.
    unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(kbd_proc), None, 0) }.ok()
}

fn install_mouse_hook() -> Option<HHOOK> {
    // SAFETY: as in `install_keyboard_hook`.
    unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0) }.ok()
}

/// Uninstalls both hooks and installs them again; called only on the
/// input thread, which owns the handles.
fn reinstall(kbd: &mut Option<HHOOK>, mouse: &mut Option<HHOOK>) {
    if let Some(h) = kbd.take() {
        // SAFETY: `h` is a live hook this thread installed.
        let _ = unsafe { UnhookWindowsHookEx(h) };
    }
    if let Some(h) = mouse.take() {
        // SAFETY: as above.
        let _ = unsafe { UnhookWindowsHookEx(h) };
    }
    *kbd = install_keyboard_hook();
    *mouse = install_mouse_hook();
}

// ---------------------------------------------------------------------------
// Probes (§1.3). SendInput calls run on the input thread, never in a
// callback — the callback-side part is two atomics.
// ---------------------------------------------------------------------------

/// Injects one `INPUT` batch; `true` when the OS accepted every item.
fn send(inputs: &[INPUT]) -> bool {
    // SAFETY: `inputs` is a valid slice for the duration of the call.
    (unsafe { SendInput(inputs, size_of::<INPUT>() as i32) }) as usize == inputs.len()
}

/// Virtual-desktop pixel -> SendInput normalised coordinate, pixel-centre
/// buckets (ADR 0001 decision 2). The probe's landing point does not
/// matter — the callback swallows the event — but the same formula keeps
/// the arithmetic consistent with the injector (T3).
fn norm(v: i32, origin: i32, size: i32) -> i32 {
    if size <= 0 {
        return 0;
    }
    let p = v as i64 - origin as i64;
    if p < 0 {
        return 0;
    }
    if p >= size as i64 {
        return 65535;
    }
    ((p * 65536 + 32768) / size as i64).clamp(0, 65535) as i32
}

/// `(origin_x, origin_y, width, height)` of the virtual desktop.
fn virtual_desktop() -> (i32, i32, i32, i32) {
    // SAFETY: pure getters.
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// Injects the mouse-hook probe: an absolute `VIRTUALDESK` move to the
/// current cursor position tagged `PROBE_MAGIC` (a `(0,0)` relative move
/// is dropped by `win32k` before the LL hook runs — ADR 0001 decision 5).
/// `false` when `GetCursorPos`/`SendInput` failed — inconclusive, never
/// a miss.
fn inject_mouse_probe() -> bool {
    let mut pt = POINT::default();
    // SAFETY: `pt` is a live out-pointer.
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return false;
    }
    let (ox, oy, w, h) = virtual_desktop();
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: norm(pt.x, ox, w),
                dy: norm(pt.y, oy, h),
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: PROBE_MAGIC,
            },
        },
    };
    send(&[input])
}

/// Injects the keyboard-hook probe: a down+up of the unassigned
/// `PROBE_VK` tagged `PROBE_KEY_MAGIC`. `false` when `SendInput` failed —
/// inconclusive.
fn inject_key_probe() -> bool {
    let key = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(PROBE_VK),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: PROBE_KEY_MAGIC,
            },
        },
    };
    send(&[key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)])
}

/// Opens a probe round: clears the seen flags, injects the probes and
/// arms the slots whose sends were accepted. Returns whether both hooks
/// are known to work already.
///
/// A hook that real input has reached since the last round gets no
/// probe, unless the pump `stalled` after that. Among the movements of a
/// busy hand a probe does harm: Windows 11 may swap the flags of mouse
/// events that come at the same moment, and a probe sent right after a
/// movement comes at the same moment.
fn start_probe_cycle(probes: &mut ProbeState, deadline: &mut u64, now: u64, stalled: bool) -> bool {
    let works = |seen: &AtomicBool| seen.swap(false, Ordering::SeqCst) && !stalled;
    let mouse = works(STATE.probe_mouse_seen());
    let key = works(STATE.probe_key_seen());
    probes.working(mouse, key);
    probes.arm(!mouse && inject_mouse_probe(), !key && inject_key_probe());
    *deadline = now + PROBE_WINDOW_MS;
    mouse && key
}

// ---------------------------------------------------------------------------
// Callbacks. No locks, no allocation, no I/O; return fast.
// ---------------------------------------------------------------------------

unsafe extern "system" fn kbd_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match catch_unwind(AssertUnwindSafe(|| kbd_inner(code, wparam, lparam))) {
        Ok(v) => v,
        // SAFETY: passing through on panic is always safe for the caller.
        Err(_) => unsafe { CallNextHookEx(None, code, wparam, lparam) },
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match catch_unwind(AssertUnwindSafe(|| mouse_inner(code, wparam, lparam))) {
        Ok(v) => v,
        // SAFETY: as above.
        Err(_) => unsafe { CallNextHookEx(None, code, wparam, lparam) },
    }
}

fn kbd_inner(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: forwarding untouched is required when nCode < 0.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    STATE.probe_key_seen().store(true, Ordering::Release);
    // SAFETY: for WH_KEYBOARD_LL with nCode >= 0, lparam points to a
    // valid KBDLLHOOKSTRUCT owned by the OS for the callback's duration.
    let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    let msg = wparam.0 as u32;
    let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
    if !matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP) {
        // SAFETY: forwarding unchanged.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    let injected = k.flags.contains(LLKHF_INJECTED);
    let extra = k.dwExtraInfo;

    // Our own liveness probe: swallowed, so that it never reaches the
    // ring or any application.
    if injected && extra == PROBE_KEY_MAGIC {
        return LRESULT(1);
    }
    // Self-injection skip needs the injected flag AND our magic. The
    // skip means our own injected keys never reach `note_key`, so if
    // this process injects modifiers while capturing, held state can
    // diverge from the OS — acceptable: injection only runs on the
    // target side, where local modifiers are not ours to track.
    if state::is_self_injection(injected, extra) {
        // SAFETY: forwarding unchanged.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    // Follows the key it belongs to: kept from this PC's apps exactly
    // when that one is, and reported to nobody.
    if state::is_made_up(k.scanCode) {
        let now = state::now_ms();
        if STATE.keeps(false, now) || gate_swallow(&STATE, now) {
            return LRESULT(1);
        }
        // SAFETY: forwarding unchanged.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let vk = k.vkCode as u16;
    STATE.note_key(vk, down);

    // Hotkeys are matched before the swallow decision: the panic chord
    // must stay reachable while swallowing (I2) and while the engine is
    // deadlocked.
    if down {
        match hotkey::classify(vk, STATE.held_mask(), &STATE.hotkeys()) {
            Some(Matched::Panic) => {
                // The latch dedupes auto-repeat: a held chord's repeats
                // are still swallowed but must not re-queue (I5).
                if STATE.hotkey_latch() != vk {
                    STATE.latch_hotkey(vk);
                    // Local control returns in this callback; the engine
                    // is told through the ring.
                    STATE.clear_swallow();
                    state::queue_event(&EVENT_RING, &STATE, CaptureEvent::PanicHotkey);
                }
                return LRESULT(1);
            }
            Some(other) => {
                if STATE.hotkey_latch() != vk {
                    STATE.latch_hotkey(vk);
                    let event = match other {
                        Matched::SendWindow => CaptureEvent::SendWindow,
                        _ => CaptureEvent::LockCursorToggled,
                    };
                    state::queue_event(&EVENT_RING, &STATE, event);
                }
                return LRESULT(1);
            }
            None => {}
        }
    } else if STATE.hotkey_latch() == vk {
        STATE.latch_hotkey(0);
    }

    let now = state::now_ms();
    let kept = report(
        InputEvent::Key {
            scan_code: k.scanCode as u16,
            vk,
            extended: k.flags.contains(LLKHF_EXTENDED),
            down,
        },
        false,
        now,
    );
    let escape = vk == VK_ESCAPE.0 && STATE.keeps_escape(down, now);
    if kept || escape || gate_swallow(&STATE, now) {
        return LRESULT(1);
    }
    // SAFETY: forwarding unchanged.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Tells the engine what this PC's own user did, and whether no program may get it, as
/// the mouse is lent. A finger touches the very place it means, so that needs no mouse.
/// Keys, buttons and the wheel are non-droppable; overflow fails open.
fn report(event: InputEvent, by_touch: bool, now: u64) -> bool {
    let kept = !by_touch && STATE.keeps(true, now);
    let event = if kept {
        CaptureEvent::Kept(event)
    } else {
        CaptureEvent::Input(event)
    };
    state::queue_event(&EVENT_RING, &STATE, event) && kept
}

fn mouse_inner(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: forwarding untouched is required when nCode < 0.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    STATE.probe_mouse_seen().store(true, Ordering::Release);
    // SAFETY: for WH_MOUSE_LL with nCode >= 0, lparam points to a valid
    // MSLLHOOKSTRUCT owned by the OS for the callback's duration.
    let m = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
    let msg = wparam.0 as u32;
    let injected = (m.flags & LLMHF_INJECTED) != 0;
    let extra = m.dwExtraInfo;

    if injected && extra == PROBE_MAGIC {
        return LRESULT(1);
    }
    if state::is_self_injection(injected, extra) {
        // SAFETY: forwarding unchanged.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    // High word of mouseData: signed wheel delta on WM_MOUSEWHEEL, the
    // XBUTTON id on WM_XBUTTON*; the low word is always 0.
    let hi_word = ((m.mouseData >> 16) as u16) as i16 as i32;
    let xbtn = (m.mouseData >> 16) & 0xFFFF;
    let (now, by_touch) = (state::now_ms(), state::is_touch(extra));
    let kept = match msg {
        WM_MOUSEMOVE => {
            let at = PxPoint {
                x: m.pt.x,
                y: m.pt.y,
            };
            if STATE.predates_jump(at, now) {
                return LRESULT(1);
            }
            let seq = STATE.next_hook_move();
            let lent = !by_touch && STATE.keeps(false, now);
            if lent || STATE.parked() && STATE.swallowing() {
                let mut cursor = POINT::default();
                // SAFETY: `cursor` is a live, writable POINT.
                let known = unsafe { GetCursorPos(&mut cursor) }.is_ok();
                let (dx, dy) = (at.x - cursor.x, at.y - cursor.y);
                if known && (dx != 0 || dy != 0) {
                    if lent {
                        let event = CaptureEvent::Kept(InputEvent::MouseDelta { dx, dy });
                        MOTION_RING.push_overwrite(Queued { after: seq, event });
                    } else {
                        HOOK_DELTA_RING.push_overwrite(HookMove { seq, dx, dy });
                    }
                }
            }
            if !lent {
                MOTION_RING.push_overwrite(Queued {
                    after: seq,
                    event: CaptureEvent::Input(InputEvent::MouseMove {
                        x: m.pt.x,
                        y: m.pt.y,
                    }),
                });
            }
            lent
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let (button, down) = match msg {
                WM_LBUTTONDOWN => (MouseButton::Left, true),
                WM_LBUTTONUP => (MouseButton::Left, false),
                WM_RBUTTONDOWN => (MouseButton::Right, true),
                WM_RBUTTONUP => (MouseButton::Right, false),
                WM_MBUTTONDOWN => (MouseButton::Middle, true),
                WM_MBUTTONUP => (MouseButton::Middle, false),
                _ => match xbutton(xbtn) {
                    Some(button) => (button, msg == WM_XBUTTONDOWN),
                    // An XBUTTON id we do not model: the remote cannot
                    // reproduce it, so pass it through even under
                    // swallow rather than eat a local click silently.
                    None => {
                        // SAFETY: forwarding unchanged.
                        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
                    }
                },
            };
            let (x, y) = (m.pt.x, m.pt.y);
            report(
                InputEvent::MouseButton { button, down, x, y },
                by_touch,
                now,
            )
        }
        WM_MOUSEWHEEL => report(InputEvent::Wheel { dx: 0, dy: hi_word }, by_touch, now),
        WM_MOUSEHWHEEL => report(InputEvent::Wheel { dx: hi_word, dy: 0 }, by_touch, now),
        _ => {
            // SAFETY: forwarding a message we do not model.
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        }
    };
    if kept || gate_swallow(&STATE, now) {
        return LRESULT(1);
    }
    // SAFETY: forwarding unchanged.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
