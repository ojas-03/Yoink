//! Raw-input sink on its own thread: a message-only window registered with
//! RIDEV_INPUTSINK for the mouse (usage page 1, usage 2) and keyboard
//! (page 1, usage 6). Used for two measurements:
//!
//! * `listen --raw`: unclamped mouse deltas vs LL-hook positions at the
//!   screen edge, and whether raw input still flows while the mouse hook
//!   swallows.
//! * `inject-keys`: ground truth for whether injected scan codes arrive with
//!   the right make code and extended-key flag.

use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RIDEV_INPUTSINK,
    RIDEV_REMOVE, RID_INPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, PeekMessageW,
    PostThreadMessageW, RegisterClassW, TranslateMessage, UnregisterClassW, HWND_MESSAGE, MSG,
    PM_NOREMOVE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT, WM_QUIT, WNDCLASSW, WNDPROC,
};

use crate::state::*;

// Documented raw-input constants; kept as literals where the windows-crate
// type name is uncertain rather than guessing at a newtype.
const RIM_MOUSE_U32: u32 = 0;
const RIM_KEYBOARD_U32: u32 = 1;
const RI_KEY_BREAK: u16 = 0x01;
const RI_KEY_E0: u16 = 0x02;
const RI_KEY_E1: u16 = 0x04;
const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
const HID_USAGE_GENERIC_KEYBOARD: u16 = 0x06;

pub struct RawThread {
    pub tid: u32,
    handle: JoinHandle<()>,
}

impl RawThread {
    pub fn stop(self) {
        unsafe {
            // SAFETY: tid is a live thread id owned by this guard.
            let _ = PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        let _ = self.handle.join();
    }
}

/// Register a window class on the calling thread. Shared by the raw sink and
/// the cursor-hiding shim window.
pub fn register_class(
    name: windows::core::PCWSTR,
    proc: WNDPROC,
    cursor: windows::Win32::UI::WindowsAndMessaging::HCURSOR,
) -> Result<HINSTANCE, String> {
    unsafe {
        // SAFETY: the class name is a static string; the wndproc outlives the
        // class (function pointer).
        let hmodule = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let hinst = HINSTANCE(hmodule.0);
        let wc = WNDCLASSW {
            lpfnWndProc: proc,
            hInstance: hinst,
            hCursor: cursor,
            lpszClassName: name,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            return Err("RegisterClassW failed".to_string());
        }
        Ok(hinst)
    }
}

/// Create a message-only window on the calling thread.
pub fn message_window(class: windows::core::PCWSTR, hinst: HINSTANCE) -> Result<HWND, String> {
    unsafe {
        // SAFETY: standard creation call; parent HWND_MESSAGE makes it
        // message-only.
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("s1-raw"),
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
        .map_err(|e| e.to_string())
    }
}

/// Spawn the raw-input sink thread (message-only window + pump + registered
/// devices). Returns once ready.
pub fn spawn() -> Result<RawThread, String> {
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || run(tx));
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(tid)) => Ok(RawThread { tid, handle }),
        Ok(Err(e)) => {
            let _ = handle.join();
            Err(e)
        }
        Err(_) => Err("raw thread did not signal readiness".to_string()),
    }
}

fn run(ready: mpsc::Sender<Result<u32, String>>) {
    let result: Result<(), String> = (|| {
        // SAFETY: window/device teardown happens before this thread exits;
        // the wndproc only dereferences WM_INPUT payloads per the contract.
        unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            let tid = GetCurrentThreadId();
            let hinst = register_class(w!("YoinkS1Raw"), Some(raw_wnd_proc), Default::default())?;
            let hwnd = message_window(w!("YoinkS1Raw"), hinst)?;
            let devices = [
                RAWINPUTDEVICE {
                    usUsagePage: HID_USAGE_PAGE_GENERIC,
                    usUsage: HID_USAGE_GENERIC_MOUSE,
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                },
                RAWINPUTDEVICE {
                    usUsagePage: HID_USAGE_PAGE_GENERIC,
                    usUsage: HID_USAGE_GENERIC_KEYBOARD,
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                },
            ];
            RegisterRawInputDevices(&devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32)
                .map_err(|e| e.to_string())?;
            let _ = ready.send(Ok(tid));

            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }

            // I10: stop receiving raw input and tear down the window.
            let remove = [
                RAWINPUTDEVICE {
                    usUsagePage: HID_USAGE_PAGE_GENERIC,
                    usUsage: HID_USAGE_GENERIC_MOUSE,
                    dwFlags: RIDEV_REMOVE,
                    hwndTarget: HWND::default(),
                },
                RAWINPUTDEVICE {
                    usUsagePage: HID_USAGE_PAGE_GENERIC,
                    usUsage: HID_USAGE_GENERIC_KEYBOARD,
                    dwFlags: RIDEV_REMOVE,
                    hwndTarget: HWND::default(),
                },
            ];
            let _ = RegisterRawInputDevices(&remove, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(w!("YoinkS1Raw"), Some(hinst));
            Ok(())
        }
    })();
    if let Err(e) = result {
        let _ = ready.send(Err(e));
    }
}

unsafe extern "system" fn raw_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // I5: never unwind across an extern "system" FFI boundary.
    std::panic::catch_unwind(|| {
        if msg == WM_INPUT {
            let _ = std::panic::catch_unwind(|| handle_input(lparam));
        }
        // SAFETY: default processing for everything we did not consume.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    })
    .unwrap_or(LRESULT(0))
}

/// SAFETY: called on the raw thread inside message dispatch; lparam is a
/// valid HRAWINPUT for the duration of the WM_INPUT message.
fn handle_input(lparam: LPARAM) {
    let hraw = HRAWINPUT(lparam.0 as _);
    let header_size = std::mem::size_of::<windows::Win32::UI::Input::RAWINPUTHEADER>() as u32;
    let mut size: u32 = 0;
    unsafe {
        let _ = GetRawInputData(hraw, RID_INPUT, None, &mut size, header_size);
    }
    if size == 0 || size > 4096 {
        return;
    }
    let mut buf = [0u8; 4096];
    let got = unsafe {
        GetRawInputData(
            hraw,
            RID_INPUT,
            Some(buf.as_mut_ptr() as *mut _),
            &mut size,
            header_size,
        )
    };
    if got != size {
        return;
    }
    // SAFETY: `buf` holds `size` bytes of a valid RAWINPUT just written by
    // GetRawInputData.
    let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
    // Null hDevice in RAWINPUTHEADER indicates SendInput-synthesised input
    // rather than a physical HID device.
    let synth_flag = if raw.header.hDevice.0.is_null() {
        FLAG_INJECTED
    } else {
        0
    };
    match raw.header.dwType {
        RIM_MOUSE_U32 => {
            // SAFETY: dwType says the union holds the mouse member.
            let m = unsafe { raw.data.mouse };
            if m.lLastX != 0 || m.lLastY != 0 {
                RAW_RING.push(Ev {
                    kind: EV_RAW_MOVE,
                    flags: synth_flag,
                    scan: 0,
                    x: m.lLastX,
                    y: m.lLastY,
                    data: 0,
                    ts_unix_ms: unix_ms(),
                });
            }
        }
        RIM_KEYBOARD_U32 => {
            // SAFETY: dwType says the union holds the keyboard member.
            let k = unsafe { raw.data.keyboard };
            let mut flags = synth_flag;
            if k.Flags & (RI_KEY_E0 | RI_KEY_E1) != 0 {
                flags |= FLAG_EXT;
            }
            if k.Flags & RI_KEY_BREAK != 0 {
                flags |= FLAG_UP;
            }
            RAW_RING.push(Ev {
                kind: EV_RAW_KEY,
                flags,
                scan: k.MakeCode,
                x: 0,
                y: 0,
                data: k.VKey as i32,
                ts_unix_ms: unix_ms(),
            });
        }
        _ => {}
    }
}
