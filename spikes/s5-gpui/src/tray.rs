//! Minimal system-tray icon via raw Win32 (`Shell_NotifyIconW`).
//!
//! `gpui-tray` 0.3.0 was rejected: its default backend depends on a git
//! revision of the old `zed-industries/zed` repo (`gpui` 0.2.2), which is a
//! second, type-incompatible copy of GPUI next to crates.io `gpui =0.3.0`.
//!
//! Design: a dedicated OS thread owns a message-only window (`HWND_MESSAGE`
//! parent). The tray callback message `WM_TRAY_CALLBACK` arrives on that
//! thread's own message loop; the wndproc translates clicks into
//! [`TrayEvent`]s pushed over a `std::sync::mpsc` channel. The GPUI view
//! polls the receiver from a `cx.spawn` task (see `main.rs`) — no entity is
//! ever touched from the OS callback, satisfying the "background threads
//! never touch UI state" rule.
//!
//! `uVersion` is left at 0 (pre-4.0 semantics): `lParam` then carries the
//! mouse message id directly (`WM_LBUTTONUP`, ...), which avoids touching
//! the `Anonymous` union field of `NOTIFYICONDATAW`.

use std::sync::OnceLock;
use std::sync::mpsc::{self, Sender};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HICON,
    HWND_MESSAGE, IDI_APPLICATION, LoadIconW, MSG, PostQuitMessage, PostThreadMessageW,
    RegisterClassW, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_DESTROY,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_QUIT, WM_RBUTTONDBLCLK, WM_RBUTTONUP, WNDCLASSW,
};
use windows::core::PCWSTR;

/// Private window message the tray icon posts back to `wndproc`.
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;

/// Stable `uID` for `Shell_NotifyIconW` (one icon per process is plenty for
/// the spike).
const TRAY_ID: u32 = 1;

/// Click notifications forwarded to the GPUI view.
#[derive(Debug, Clone, Copy)]
pub enum TrayEvent {
    LeftClick,
    RightClick,
}

/// Sender stashed in a `static` so the wndproc (a plain function pointer,
/// no userdata plumbing via `GWLP_USERDATA`) can reach it. `OnceLock` keeps
/// this interior-mutability-free; `Sender` is `Send + Sync`.
static EVENTS: OnceLock<Sender<TrayEvent>> = OnceLock::new();

/// Handle to the running tray thread. Dropping it asks the thread's message
/// loop to quit; the loop removes the icon (`NIM_DELETE`) on the way out.
pub struct Tray {
    thread_id: u32,
}

/// Spawns the tray thread, registers the window class + message-only window,
/// and adds the notification icon. Blocks until the thread reports its Win32
/// thread id (or failure, yielding id 0).
pub fn install(events: Sender<TrayEvent>) -> Tray {
    // Ignore a second install: one tray icon per process.
    let _ = EVENTS.set(events);

    let (tid_tx, tid_rx) = mpsc::channel();
    std::thread::spawn(move || {
        // SAFETY: all Win32 calls inside run() are made on this dedicated
        // thread; the window it creates is message-only and owned by it.
        unsafe { run(tid_tx) }
    });
    let thread_id = tid_rx.recv().unwrap_or(0);
    Tray { thread_id }
}

impl Drop for Tray {
    fn drop(&mut self) {
        if self.thread_id != 0 {
            // SAFETY: posts WM_QUIT to a thread id this handle owns. If the
            // thread already exited the post is a documented no-op failure.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Thread body: class registration, message-only window, icon, message loop.
///
/// SAFETY: every call in here is a classic single-threaded Win32 sequence on
/// this thread. `wndproc` is a valid `WNDPROC`; `class_name` outlives the
/// window because both live for the whole function and the window is
/// destroyed before return.
unsafe fn run(tid_tx: Sender<u32>) {
    // SAFETY (whole body): every call in here is a classic single-threaded
    // Win32 sequence on this thread, as documented above.
    unsafe {
        let instance = GetModuleHandleW(PCWSTR::null())
            .map(windows::Win32::Foundation::HINSTANCE::from)
            .unwrap_or_default();

        let class_name: Vec<u16> = "YoinkS5TrayWnd\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        // If the class is already registered (e.g. a previous run in the same
        // process) this fails benignly; CreateWindowExW below still finds it.
        let _ = RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        );
        let Ok(hwnd) = hwnd else {
            let _ = tid_tx.send(0);
            return;
        };

        // Stock application icon — no resources or GDI needed for the spike.
        let icon: HICON = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();

        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: icon,
            ..Default::default()
        };
        let tip: Vec<u16> = "Yoink S5 spike".encode_utf16().collect();
        let tip_len = tip.len().min(nid.szTip.len() - 1);
        nid.szTip[..tip_len].copy_from_slice(&tip[..tip_len]);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        // Report our Win32 thread id so `Tray::drop` can post WM_QUIT later.
        let _ = tid_tx.send(GetCurrentThreadId());

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }

        // Loop ended via WM_QUIT: remove the icon and the window.
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ID,
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        let _ = DestroyWindow(hwnd);
    }
}

/// Message-only window proc. With `uVersion = 0`, `lParam` of
/// `WM_TRAY_CALLBACK` is the original mouse message id.
///
/// SAFETY: standard WNDPROC contract — called by `DispatchMessageW` on the
/// owning thread with valid parameters; only reads a static `OnceLock` and
/// sends on a channel.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY_CALLBACK => {
            let event = match l.0 as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => Some(TrayEvent::LeftClick),
                WM_RBUTTONUP | WM_RBUTTONDBLCLK => Some(TrayEvent::RightClick),
                _ => None,
            };
            if let Some(event) = event
                && let Some(tx) = EVENTS.get()
                // Receiver gone (view dropped): self-destruct the window so
                // the icon disappears instead of leaking.
                && tx.send(event).is_err()
            {
                // SAFETY: `hwnd` is this window's own handle.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: posting quit for this thread's own loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: forwarding unhandled messages is the normal wndproc path.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}
