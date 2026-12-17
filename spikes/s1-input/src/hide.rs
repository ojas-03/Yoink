//! `hide-cursor` — three cursor-hiding techniques, scored on whether they
//! survive `taskkill /F` (kill -9) without leaving the cursor hidden:
//!
//! * `park`    — SetCursorPos into a corner. Trivially crash-safe, but any
//!               real mouse movement brings the cursor back, so it only
//!               "hides" a still cursor.
//! * `blank`   — SetSystemCursor with a fully transparent cursor. Global,
//!               persistent — and NOT crash-safe: kill the process and the
//!               arrow stays blank until SPI_SETCURSORS or a reboot.
//! * `overlay` — an 8x8 almost-invisible topmost window that follows the
//!               cursor and whose class cursor is transparent. Hides the
//!               cursor while the shim tracks it, and dies with the process,
//!               so kill -9 restores the cursor for free.

use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateCursor, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    PeekMessageW, SetCursorPos, SetLayeredWindowAttributes, SetSystemCursor, SetWindowPos,
    SystemParametersInfoW, TranslateMessage, HCURSOR, HWND_TOPMOST, LWA_ALPHA, MSG, OCR_NORMAL,
    PM_REMOVE, SPI_SETCURSORS, SWP_NOACTIVATE, SWP_NOSIZE, SWP_SHOWWINDOW,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::inject::{cursor_pos, virtual_desktop};
use crate::raw;
use crate::state::*;

/// Fully transparent 32x32 cursor (AND mask all 1s, XOR mask all 0s).
fn blank_cursor() -> Option<HCURSOR> {
    let and = [0xFFu8; 128];
    let xor = [0x00u8; 128];
    unsafe {
        // SAFETY: mask buffers outlive the call.
        CreateCursor(None, 0, 0, 32, 32, and.as_ptr().cast(), xor.as_ptr().cast()).ok()
    }
}

fn wait_loop(seconds: u64, tick_ms: u64) {
    let deadline = now_ms() + seconds * 1000;
    while now_ms() < deadline && !QUIT.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(tick_ms));
    }
}

fn restore_cursors() {
    unsafe {
        // SAFETY: SPI_SETCURSORS reloads system cursors from the registry.
        let _ = SystemParametersInfoW(
            SPI_SETCURSORS,
            0,
            None,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
}

fn park(seconds: u64) {
    let (vx, vy, cx, cy) = virtual_desktop();
    let orig = cursor_pos();
    let corner = (vx + cx - 1, vy + cy - 1);
    unsafe {
        // SAFETY: plain setter.
        let _ = SetCursorPos(corner.0, corner.1);
    }
    println!("park: cursor moved to bottom-right corner {corner:?} for {seconds}s.");
    println!("park: NOTE any real mouse movement un-hides it — this only holds a");
    println!("      still cursor. Kill -9 safe by construction (position persists).");
    wait_loop(seconds, 50);
    if let Some((x, y)) = orig {
        unsafe {
            let _ = SetCursorPos(x, y);
        }
    }
    println!("park: cursor restored to {orig:?}");
}

fn blank(seconds: u64) {
    match blank_cursor() {
        Some(cur) => unsafe {
            // SAFETY: copies the transparent pixels over the system arrow.
            let _ = SetSystemCursor(cur, OCR_NORMAL);
        },
        None => {
            eprintln!("blank: CreateCursor failed");
            return;
        }
    }
    println!("blank: system arrow replaced with a transparent cursor for {seconds}s.");
    println!("blank: WARNING — this survives process death. To test kill -9:");
    println!("         1. run `s1-input hide-cursor --method blank --seconds 600`");
    println!("         2. `taskkill //PID <pid> //F` from another console");
    println!("         3. arrow stays hidden -> NOT crash-safe");
    println!("         4. recover with `s1-input hide-cursor --restore`");
    wait_loop(seconds, 50);
    restore_cursors();
    println!("blank: system cursors reloaded via SPI_SETCURSORS");
}

unsafe extern "system" fn shim_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: no fallible work — straight to the default handler.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn overlay(seconds: u64) {
    let result: Result<(), String> = (|| {
        let cursor = blank_cursor().ok_or("CreateCursor failed")?;
        // Registers a class on this thread; destroyed with the window below.
        let hinst = raw::register_class(w!("YoinkS1Shim"), Some(shim_proc), cursor)?;
        let hwnd = unsafe {
            // SAFETY: standard topmost layered window; destroyed below (I10).
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("YoinkS1Shim"),
                w!("s1-shim"),
                WS_POPUP,
                0,
                0,
                8,
                8,
                None,
                None,
                Some(hinst),
                None,
            )
            .map_err(|e| e.to_string())?
        };
        unsafe {
            // ~3% opacity: invisible to the eye but the rect still hit-tests,
            // so the class (transparent) cursor applies over it.
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 8, LWA_ALPHA);
        }
        println!("overlay: 8x8 shim window tracking the cursor for {seconds}s.");
        println!("overlay: kill -9 test — taskkill //F leaves the cursor VISIBLE");
        println!("         (the shim window dies with the process).");
        let deadline = now_ms() + seconds * 1000;
        let mut msg = MSG::default();
        while now_ms() < deadline && !QUIT.load(Ordering::Relaxed) {
            unsafe {
                // SAFETY: pump our own thread queue; then move the shim.
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    let _ = DispatchMessageW(&msg);
                }
                let mut pt = POINT::default();
                if GetCursorPos(&mut pt).is_ok() {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        pt.x - 4,
                        pt.y - 4,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
            }
            thread::sleep(Duration::from_millis(4));
        }
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        println!("overlay: shim destroyed, cursor restored.");
        Ok(())
    })();
    if let Err(e) = result {
        eprintln!("overlay: {e}");
    }
}

pub fn run_hide(seconds: u64, method: &str) -> i32 {
    match method {
        "park" => park(seconds),
        "blank" => blank(seconds),
        "overlay" => overlay(seconds),
        "restore" => {
            restore_cursors();
            println!("restore: SPI_SETCURSORS issued");
        }
        other => {
            eprintln!("hide-cursor: unknown method '{other}' (park|blank|overlay|restore)");
            return 2;
        }
    }
    0
}
