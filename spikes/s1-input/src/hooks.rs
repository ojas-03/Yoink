//! WH_KEYBOARD_LL / WH_MOUSE_LL on a dedicated thread with its own message
//! pump.
//!
//! Design notes for the ADR:
//! * Both LL hooks are installed by one thread; their callbacks run on that
//!   thread while it pumps messages, so the pump must never block for long.
//! * Callbacks do the minimum: read the struct, push a fixed-size event to a
//!   lock-free ring, maybe swallow, return. No locks, no allocation, no I/O.
//! * Every callback is wrapped in `catch_unwind` — nothing unwinds into
//!   Windows (invariant I5).
//! * The mouse callback consults `swallow_active()` which fails open when
//!   the heartbeat is stale (invariant I1).

use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE,
    WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SYSKEYDOWN, WM_USER, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

use crate::state::*;

/// Thread message: reinstall both hooks (hook-health demo).
pub const MSG_REHOOK: u32 = WM_USER + 1;
/// Thread message: stop pumping for `wparam` ms (hook-starvation demo).
pub const MSG_STALL: u32 = WM_USER + 2;

pub struct HookThread {
    pub tid: u32,
    handle: JoinHandle<()>,
}

impl HookThread {
    /// Post WM_QUIT and join — always called on the way out (I10).
    pub fn stop(self) {
        unsafe {
            // SAFETY: tid is a live thread id owned by this guard.
            let _ = PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        let _ = self.handle.join();
    }

    pub fn post(&self, msg: u32, wparam: usize) {
        unsafe {
            // SAFETY: tid is a live thread id owned by this guard.
            let _ = PostThreadMessageW(self.tid, msg, WPARAM(wparam), LPARAM(0));
        }
    }
}

/// Spawn the hook thread, install both LL hooks, return once ready.
pub fn spawn() -> Result<HookThread, String> {
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || run(tx));
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(tid)) => Ok(HookThread { tid, handle }),
        Ok(Err(e)) => {
            let _ = handle.join();
            Err(e)
        }
        Err(_) => Err("hook thread did not signal readiness".to_string()),
    }
}

fn run(ready: mpsc::Sender<Result<u32, String>>) {
    unsafe {
        // SAFETY: every call in this block is a Win32 call; the contract of
        // each is upheld locally (message queue forced before PostThread* is
        // usable, hooks unhooked before exit).
        let mut msg = MSG::default();
        // Force creation of the thread message queue so PostThreadMessageW
        // addressed to us cannot fail.
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let tid = GetCurrentThreadId();

        // For LL hooks hmod must be NULL and dwThreadId 0; the callbacks run
        // on *this* thread while it pumps messages.
        let kbd = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kbd_proc), None, 0);
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0);
        let mut kbd_hook = kbd.ok();
        let mut mouse_hook = mouse.ok();
        if kbd_hook.is_none() || mouse_hook.is_none() {
            let kbd_ok = kbd_hook.is_some();
            let mouse_ok = mouse_hook.is_some();
            // I10: clean up whichever hook succeeded on partial install failure.
            if let Some(h) = kbd_hook.take() {
                let _ = UnhookWindowsHookEx(h);
            }
            if let Some(h) = mouse_hook.take() {
                let _ = UnhookWindowsHookEx(h);
            }
            let _ = ready.send(Err(format!(
                "SetWindowsHookExW failed (keyboard ok={kbd_ok} mouse ok={mouse_ok})"
            )));
            return;
        }
        MOUSE_HOOK_RAW.store(
            mouse_hook.map(|h| h.0 as usize).unwrap_or(0),
            Ordering::SeqCst,
        );
        let _ = ready.send(Ok(tid));

        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.hwnd == HWND::default() {
                // Thread messages have no window; handle ours directly.
                if msg.message == MSG_REHOOK {
                    reinstall(&mut kbd_hook, &mut mouse_hook);
                    continue;
                }
                if msg.message == MSG_STALL {
                    thread::sleep(Duration::from_millis(msg.wParam.0 as u64));
                    continue;
                }
            }
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }

        // I10: never leave a hook installed.
        if let Some(h) = kbd_hook.take() {
            let _ = UnhookWindowsHookEx(h);
        }
        if let Some(h) = mouse_hook.take() {
            let _ = UnhookWindowsHookEx(h);
        }
        MOUSE_HOOK_RAW.store(0, Ordering::SeqCst);
    }
}

/// SAFETY: called only on the hook thread inside its message loop; takes and
/// replaces the hook handles owned by that thread.
unsafe fn reinstall(kbd: &mut Option<HHOOK>, mouse: &mut Option<HHOOK>) {
    if let Some(h) = kbd.take() {
        let _ = UnhookWindowsHookEx(h);
    }
    if let Some(h) = mouse.take() {
        let _ = UnhookWindowsHookEx(h);
    }
    *kbd = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kbd_proc), None, 0).ok();
    *mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0).ok();
    MOUSE_HOOK_RAW.store(mouse.map(|h| h.0 as usize).unwrap_or(0), Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// Callbacks. Rule set: no panic escapes (catch_unwind), no locks/alloc/I/O,
// return fast.
// ---------------------------------------------------------------------------

unsafe extern "system" fn kbd_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let result = std::panic::catch_unwind(|| {
        let start = Instant::now();
        let v = kbd_inner(code, wparam, lparam);
        KBD_TIMING.record(start.elapsed().as_micros() as u64);
        v
    });
    match result {
        Ok(v) => v,
        // SAFETY: passing through on panic is always safe for the caller.
        Err(_) => unsafe { CallNextHookEx(None, code, wparam, lparam) },
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let result = std::panic::catch_unwind(|| {
        let start = Instant::now();
        let v = mouse_inner(code, wparam, lparam);
        MOUSE_TIMING.record(start.elapsed().as_micros() as u64);
        v
    });
    match result {
        Ok(v) => v,
        Err(_) => unsafe { CallNextHookEx(None, code, wparam, lparam) },
    }
}

fn kbd_inner(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        // SAFETY: forwarding untouched is required when nCode < 0.
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    // SAFETY: for WH_KEYBOARD_LL with nCode >= 0, lparam points to a valid
    // KBDLLHOOKSTRUCT owned by the OS for the duration of the callback.
    let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    let msg = wparam.0 as u32;
    let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    let mut flags = 0u8;
    let is_injected = (k.flags & LLKHF_INJECTED) != Default::default();
    if is_injected {
        flags |= FLAG_INJECTED;
    }
    if (k.flags & LLKHF_EXTENDED) != Default::default() {
        flags |= FLAG_EXT;
    }
    if !down {
        flags |= FLAG_UP;
    }
    if is_injected && k.dwExtraInfo == INJECT_MAGIC {
        flags |= FLAG_SELF;
    }
    if !is_injected {
        SCAN_COUNTS[(k.scanCode as usize) & 0x1FF].fetch_add(1, Ordering::Relaxed);
    }
    HOOK_RING.push(Ev {
        kind: EV_KEY,
        flags,
        scan: k.scanCode as u16,
        x: 0,
        y: 0,
        data: k.vkCode as i32,
        ts_unix_ms: unix_ms(),
    });
    // SAFETY: forwarding unchanged.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn mouse_inner(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    // SAFETY: for WH_MOUSE_LL with nCode >= 0, lparam points to a valid
    // MSLLHOOKSTRUCT owned by the OS for the duration of the callback.
    let m = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
    let msg = wparam.0 as u32;
    let mut flags = 0u8;
    let is_injected = (m.flags & LLMHF_INJECTED) != Default::default();
    if is_injected {
        flags |= FLAG_INJECTED;
    }
    if is_injected && m.dwExtraInfo == INJECT_MAGIC {
        flags |= FLAG_SELF;
    }
    if msg == WM_MOUSEMOVE
        && is_injected
        && m.dwExtraInfo == PROBE_MAGIC
        && PROBE_ARMED.load(Ordering::Acquire)
    {
        PROBE_SEEN.store(true, Ordering::SeqCst);
        // Swallow synthetic liveness probes so they never pollute HOOK_RING
        // or perturb the cursor if physical motion races GetCursorPos.
        return LRESULT(1);
    }
    // High word of mouseData: wheel delta (signed) or XBUTTON id.
    let hi_word = ((m.mouseData >> 16) as u16) as i16 as i32;
    let xbtn = (m.mouseData & 0xFFFF) as i32;
    let (kind, data, up) = match msg {
        WM_MOUSEMOVE => (EV_MOVE, 0, false),
        WM_LBUTTONDOWN => (EV_BUTTON, 1, false),
        WM_LBUTTONUP => (EV_BUTTON, 1, true),
        WM_RBUTTONDOWN => (EV_BUTTON, 2, false),
        WM_RBUTTONUP => (EV_BUTTON, 2, true),
        WM_MBUTTONDOWN => (EV_BUTTON, 3, false),
        WM_MBUTTONUP => (EV_BUTTON, 3, true),
        WM_XBUTTONDOWN => (EV_BUTTON, 3 + xbtn, false),
        WM_XBUTTONUP => (EV_BUTTON, 3 + xbtn, true),
        WM_MOUSEWHEEL => (EV_WHEEL, hi_word, false),
        WM_MOUSEHWHEEL => (EV_HWHEEL, hi_word, false),
        _ => (0, 0, false),
    };
    if up {
        flags |= FLAG_UP;
    }
    if kind != 0 {
        HOOK_RING.push(Ev {
            kind,
            flags,
            scan: 0,
            x: m.pt.x,
            y: m.pt.y,
            data,
            ts_unix_ms: unix_ms(),
        });
    }
    if swallow_active() {
        // Nonzero return: Windows swallows the event.
        return LRESULT(1);
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
