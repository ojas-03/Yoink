//! Raw-input sink on its own thread (phase-3 §1.4): a message-only
//! window registered `RIDEV_INPUTSINK` for the mouse (HID usage page 1,
//! usage 2). Raw input supplies relative deltas — the motion the
//! clamped hook position cannot express while the cursor is pinned at a
//! screen edge (needed for the held-button overshoot trigger and for
//! `Remote` motion).
//!
//! Session and power notifications do not ride this window: it exists
//! only while capture runs and, being message-only, never receives
//! broadcasts (see `sys_events`).
//!
//! Callback discipline matches the hooks: `catch_unwind` around the
//! wndproc (I5), atomics and a `Copy` ring push only (I4).

use std::cell::Cell;
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, RegisterClassW, TranslateMessage,
    UnregisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT, WM_QUIT, WNDCLASSW,
};
use windows::core::{PCWSTR, w};

use yoink_platform::{CaptureEvent, InputEvent};

use super::state::{self, INJECT_MAGIC, PROBE_KEY_MAGIC, PROBE_MAGIC, RAW_MOTION_RING};

/// HID usage page for the generic desktop controls.
const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
/// HID usage for the mouse.
const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;

/// Owns the raw-input thread. Stopping posts `WM_QUIT`; the window and
/// the raw-input registration are removed before the thread exits (I10).
#[derive(Debug)]
pub struct RawThread {
    /// Win32 id of the raw thread.
    pub tid: u32,
    handle: JoinHandle<()>,
}

impl RawThread {
    /// Posts `WM_QUIT` and joins.
    pub fn stop(self) {
        // SAFETY: `tid` is a live thread id owned by this guard; if the
        // thread already exited the post fails harmlessly.
        let _ = unsafe { PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
        let _ = self.handle.join();
    }
}

/// Spawn the raw-input thread: class, message-only window, device
/// registration, pump. `Err` carries `GetLastError`.
pub fn spawn() -> Result<RawThread, u32> {
    let (tx, rx) = mpsc::channel();
    let handle = thread::Builder::new()
        .name("yoink-input-raw".to_string())
        .spawn(move || run(tx))
        .map_err(|e| e.raw_os_error().unwrap_or(0) as u32)?;
    // Two messages per thread: its tid (sent before registration) and
    // then the setup result — a stalled setup can still be stopped
    // because the tid is already known.
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(tid)) => match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(_)) => Ok(RawThread { tid, handle }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Alive but stalled mid-setup: order it out before an
                // orphaned raw-input registration can come up.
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
    // thread message queue into existence.
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let tid = unsafe { GetCurrentThreadId() };
    // The tid goes out first so a stalled setup can still be WM_QUIT'd
    // by the spawner.
    let _ = ready.send(Ok(tid));

    let result: Result<(HINSTANCE, HWND), u32> = (|| {
        // SAFETY: a null module name returns this executable's handle.
        let hinst: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
            .map_err(|_| 0u32)?
            .into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(input_wnd_proc),
            hInstance: hinst,
            lpszClassName: w!("Yoink.Input.Raw"),
            ..Default::default()
        };
        // SAFETY: `class` is fully initialised; the class name is a
        // static string and `input_wnd_proc` matches `WNDPROC`.
        let atom = unsafe { RegisterClassW(&class) };
        if atom == 0 {
            // SAFETY: `GetLastError` only reads thread-local state.
            return Err(unsafe { GetLastError() }.0);
        }
        // SAFETY: the class was just registered on this thread; the
        // HWND_MESSAGE parent makes the window message-only. The handle
        // is destroyed below before the thread exits.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("Yoink.Input.Raw"),
                w!("yoink-raw"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinst),
                None,
            )
        }
        .map_err(|_| {
            // SAFETY: `GetLastError` only reads thread-local state.
            unsafe { GetLastError() }.0
        })?;
        let devices = [RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        }];
        // SAFETY: `devices` is a valid slice of RAWINPUTDEVICE and
        // `hwnd` is live.
        unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) }.map_err(
            |_| {
                // SAFETY: `GetLastError` only reads thread-local state.
                unsafe { GetLastError() }.0
            },
        )?;
        Ok((hinst, hwnd))
    })();

    let (hinst, hwnd) = match result {
        Ok(ok) => ok,
        Err(code) => {
            let _ = ready.send(Err(code));
            return;
        }
    };
    let _ = ready.send(Ok(tid));

    // SAFETY: `msg` is a live, writable MSG; a `None` window retrieves
    // messages for every window and thread message of this thread.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        // SAFETY: `msg` was just filled in by `GetMessageW`.
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    // I10: stop receiving raw input and tear down the window.
    let remove = [RAWINPUTDEVICE {
        usUsagePage: HID_USAGE_PAGE_GENERIC,
        usUsage: HID_USAGE_GENERIC_MOUSE,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
    }];
    // SAFETY: `remove` is a valid slice; removal is idempotent.
    let _ = unsafe { RegisterRawInputDevices(&remove, size_of::<RAWINPUTDEVICE>() as u32) };
    // SAFETY: `hwnd` was created on this thread and is destroyed once.
    let _ = unsafe { DestroyWindow(hwnd) };
    // SAFETY: unregisters the class registered above on this thread.
    let _ = unsafe { UnregisterClassW(w!("Yoink.Input.Raw"), Some(hinst)) };
}

unsafe extern "system" fn input_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        if msg == WM_INPUT {
            handle_input(lparam);
            return LRESULT(0);
        }
        // SAFETY: default processing for everything not consumed.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }))
    .unwrap_or(LRESULT(0))
}

/// Handles one `WM_INPUT`: extracts the mouse deltas and pushes a
/// droppable [`InputEvent::MouseDelta`]. `lparam` is a valid `HRAWINPUT`
/// for the message's duration.
fn handle_input(lparam: LPARAM) {
    let hraw = HRAWINPUT(lparam.0 as _);
    let header_size = size_of::<RAWINPUTHEADER>() as u32;
    let mut size: u32 = 0;
    // SAFETY: `hraw` is valid for this message; `size` is a live out-var.
    let _ = unsafe { GetRawInputData(hraw, RID_INPUT, None, &mut size, header_size) };
    if size == 0 || size as usize > size_of::<RAWINPUT>() {
        return;
    }
    let mut raw = RAWINPUT::default();
    // SAFETY: `raw` is a live, writable RAWINPUT of
    // `size_of::<RAWINPUT>()` bytes, which bounds the copy; the header
    // size matches the struct.
    let got = unsafe {
        GetRawInputData(
            hraw,
            RID_INPUT,
            Some(&mut raw as *mut RAWINPUT as *mut core::ffi::c_void),
            &mut size,
            header_size,
        )
    };
    if got != size {
        return;
    }
    if raw.header.dwType != RIM_TYPEMOUSE.0 {
        return;
    }
    // SAFETY: `dwType` says the union holds the mouse member.
    let m = unsafe { raw.data.mouse };
    if is_own_injection(raw.header.hDevice.0.is_null(), m.ulExtraInformation) {
        return;
    }
    let moved = SOURCE.with(|source| {
        let mut from = source.get();
        let absolute = m.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 != 0;
        let device = raw.header.hDevice.0 as isize;
        let moved = from.is_movement(device, absolute, m.lLastX, m.lLastY, state::now_ms());
        source.set(from);
        moved
    });
    if !moved {
        return;
    }
    RAW_MOTION_RING.push_overwrite(CaptureEvent::Input(InputEvent::MouseDelta {
        dx: m.lLastX,
        dy: m.lLastY,
    }));
}

/// The largest movement recognised in a report that claims to be a
/// position. Positions span 0 to 65535, so a real one is this small only
/// in the corner of the screens.
const MISMARKED_MAX: u32 = 1_000;
/// A device that has moved within this time reports movements.
const MOVES_MS: u64 = 1_000;

thread_local! {
    /// Only the raw thread uses it.
    static SOURCE: Cell<Source> = const { Cell::new(Source { device: 0, moved_ms: None }) };
}

/// Where the last movement came from.
#[derive(Debug, Default, Clone, Copy)]
struct Source {
    device: isize,
    moved_ms: Option<u64>,
}

impl Source {
    /// Whether a report tells a movement. Some digitizers and remote
    /// control tools report positions instead, which are no use here.
    ///
    /// A mouse never does, but when two mouse events come at the same
    /// moment Windows 11 may swap their flags. The movement then claims
    /// to be a position; dropping it left the other PC's cursor short.
    fn is_movement(&mut self, device: isize, absolute: bool, x: i32, y: i32, now_ms: u64) -> bool {
        if x == 0 && y == 0 {
            return false;
        }
        if absolute {
            let mouse = self.device == device
                && self
                    .moved_ms
                    .is_some_and(|at| now_ms.saturating_sub(at) <= MOVES_MS);
            return mouse && x.unsigned_abs().max(y.unsigned_abs()) <= MISMARKED_MAX;
        }
        (self.device, self.moved_ms) = (device, Some(now_ms));
        true
    }
}

/// Whether a raw mouse report is one of Yoink's own `SendInput` events
/// (probes, or a target's injected input). Synthesised input arrives
/// with a null device handle — but so does every precision touchpad,
/// whose reports the kernel filters and strips of the handle. Dropping
/// on the handle alone lost all touchpad motion, so a laptop could never
/// push across an edge (alpha finding). Yoink's own events are told
/// apart by their extra-info tag; other injectors count as real input,
/// as the spec asks (only Yoink's events are skipped).
fn is_own_injection(null_device: bool, extra: u32) -> bool {
    null_device && [INJECT_MAGIC, PROBE_MAGIC, PROBE_KEY_MAGIC].contains(&(extra as usize))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seen on two PCs: when two mouse events come at the same moment,
    /// Windows 11 may swap their flags, and a movement claims to be a
    /// position.
    #[test]
    fn a_movement_marked_as_a_position_still_counts() {
        let (mouse, tablet) = (7, 9);
        let mut from = Source::default();
        // Nothing known about the device yet.
        assert!(!from.is_movement(mouse, true, 7, 0, 1_000));
        assert!(from.is_movement(mouse, false, -7, 2, 1_010));
        assert!(from.is_movement(mouse, true, 7, 0, 1_020));
        assert!(from.is_movement(mouse, true, -40, 12, 1_900));
        // A real position, from a tool that shares the null device.
        assert!(!from.is_movement(mouse, true, 32_780, 30_000, 1_910));
        assert!(!from.is_movement(mouse, true, 5, 30_000, 1_920));
        // Another device, or a mouse that has rested for long.
        assert!(!from.is_movement(tablet, true, 5, 5, 1_930));
        assert!(!from.is_movement(mouse, true, 7, 0, 3_000));
        // No movement at all.
        assert!(!from.is_movement(mouse, false, 0, 0, 3_010));
    }

    #[test]
    fn touchpad_motion_counts_and_own_injections_do_not() {
        // A precision touchpad: null handle, no tag.
        assert!(!is_own_injection(true, 0));
        // A physical mouse: real handle.
        assert!(!is_own_injection(false, 0));
        // Another injector (e.g. a macro tool) is real input.
        assert!(!is_own_injection(true, 0x1234));
        // Yoink's own injections and probes are skipped.
        assert!(is_own_injection(true, INJECT_MAGIC as u32));
        assert!(is_own_injection(true, PROBE_MAGIC as u32));
        assert!(is_own_injection(true, PROBE_KEY_MAGIC as u32));
    }
}
