//! SendInput-based injection and the measurement commands built on it:
//! `inject`, `inject --grid` and `inject-keys`.

use std::mem::size_of;
use std::thread;
use std::time::Duration;

use windows::core::BOOL;
use windows::Win32::Foundation::{LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SetCursorPos, MONITORINFOF_PRIMARY, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::ringbuf::Ring;
use crate::state::*;

#[derive(Clone, Debug)]
pub struct MonitorDesc {
    pub name: String,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub primary: bool,
    pub dpi_x: u32,
    pub dpi_y: u32,
}

unsafe extern "system" fn enum_monitor_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    // I5: never unwind across an extern "system" FFI boundary.
    std::panic::catch_unwind(|| {
        // SAFETY: `lparam` points to the caller's `Vec<MonitorDesc>` on the stack
        // for the synchronous duration of `EnumDisplayMonitors`.
        let out = unsafe { &mut *(lparam.0 as *mut Vec<MonitorDesc>) };
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        let ok = unsafe {
            GetMonitorInfoW(hmon, (&mut mi as *mut MONITORINFOEXW).cast::<MONITORINFO>())
        };
        if ok.as_bool() {
            let rc = mi.monitorInfo.rcMonitor;
            let primary = (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
            let nul = mi
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(mi.szDevice.len());
            let name = String::from_utf16_lossy(&mi.szDevice[..nul]);
            let mut dpi_x = 0u32;
            let mut dpi_y = 0u32;
            let _ = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
            out.push(MonitorDesc {
                name,
                left: rc.left,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
                primary,
                dpi_x,
                dpi_y,
            });
        }
        BOOL(1)
    })
    .unwrap_or(BOOL(0))
}

/// Enumerate physical monitor rectangles under Per-Monitor-V2 DPI awareness.
pub fn enumerate_monitors() -> Vec<MonitorDesc> {
    let mut mons: Vec<MonitorDesc> = Vec::new();
    unsafe {
        // SAFETY: synchronous Win32 enumeration into stack-owned `mons`.
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_proc),
            LPARAM((&mut mons as *mut Vec<MonitorDesc>) as isize),
        );
    }
    mons
}

/// `GetSystemMetrics(SM_*VIRTUALSCREEN)` bounding box (system-DPI virtualized
/// when monitors have mixed DPIs).
pub fn sm_virtual_desktop() -> (i32, i32, i32, i32) {
    unsafe {
        // SAFETY: pure getters.
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// `(origin_x, origin_y, width, height)` of the virtual desktop in physical
/// pixels, computed as the union of `EnumDisplayMonitors` physical `rcMonitor`
/// rects without heap allocation (falling back to `GetSystemMetrics` if
/// enumeration yields no monitors).
pub fn virtual_desktop() -> (i32, i32, i32, i32) {
    struct Bounds {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        any: bool,
    }
    unsafe extern "system" fn bounds_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _clip: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // I5: never unwind across an extern "system" FFI boundary.
        std::panic::catch_unwind(|| {
            // SAFETY: `lparam` points to stack-owned `Bounds` for this call.
            let b = unsafe { &mut *(lparam.0 as *mut Bounds) };
            let mut mi = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
                let rc = mi.rcMonitor;
                if !b.any {
                    b.left = rc.left;
                    b.top = rc.top;
                    b.right = rc.right;
                    b.bottom = rc.bottom;
                    b.any = true;
                } else {
                    b.left = b.left.min(rc.left);
                    b.top = b.top.min(rc.top);
                    b.right = b.right.max(rc.right);
                    b.bottom = b.bottom.max(rc.bottom);
                }
            }
            BOOL(1)
        })
        .unwrap_or(BOOL(0))
    }
    let mut b = Bounds {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
        any: false,
    };
    unsafe {
        // SAFETY: synchronous Win32 enumeration into stack-owned `b`.
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(bounds_proc),
            LPARAM((&mut b as *mut Bounds) as isize),
        );
    }
    if !b.any {
        return sm_virtual_desktop();
    }
    let width = (b.right as i64 - b.left as i64).clamp(1, i32::MAX as i64) as i32;
    let height = (b.bottom as i64 - b.top as i64).clamp(1, i32::MAX as i64) as i32;
    (b.left, b.top, width, height)
}

/// Virtual-desktop pixel -> SendInput normalised coordinate (`0..=65535` over
/// the whole virtual desktop, requires `MOUSEEVENTF_VIRTUALDESK`).
///
/// `win32k` maps normalised coordinate `n` back to pixel
/// `origin + ((n * size) >> 16)` (`[0, 65536)` divided into `size` equal-width
/// buckets). Targeting the centre of pixel `v`'s bucket
/// `((v - origin) * 65536 + 32768) / size` lands cleanly inside bucket `v` for
/// every pixel, whereas `(v - origin) * 65535 / (size - 1)` undershoots bucket
/// boundaries (e.g. `v = 1` on width 1920 yields `n = 34`, which `win32k`
/// truncates to `(34 * 1920) >> 16 = 0`).
pub fn norm(v: i32, origin: i32, size: i32) -> i32 {
    if size <= 0 {
        return 0;
    }
    let p = v as i64 - origin as i64;
    let sz = size as i64;
    if p < 0 {
        return 0;
    }
    if p >= sz {
        return 65535;
    }
    let n = (p * 65536 + 32768) / sz;
    n.clamp(0, 65535) as i32
}

/// Legacy `(v - origin) * 65535 / (size - 1)` formula kept only so
/// `inject --grid` and unit tests can contrast its boundary off-by-1 against
/// `norm`.
fn norm_legacy(v: i32, origin: i32, size: i32) -> i32 {
    if size <= 1 {
        return 0;
    }
    let p = v as i64 - origin as i64;
    let denom = size as i64 - 1;
    let n = (p * 65535 + denom / 2) / denom;
    n.clamp(0, 65535) as i32
}

/// SAFETY wrapper: `inputs` is a valid slice for the duration of the call.
fn send(inputs: &[INPUT]) -> u32 {
    unsafe { SendInput(inputs, size_of::<INPUT>() as i32) }
}

fn mouse_input(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_MAGIC,
            },
        },
    }
}

fn key_input_scan(scan: u16, ext: bool, down: bool) -> INPUT {
    let mut f = KEYEVENTF_SCANCODE;
    if ext {
        f |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        f |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan,
                dwFlags: f,
                time: 0,
                dwExtraInfo: INJECT_MAGIC,
            },
        },
    }
}

fn key_input_vk(vk: u16, down: bool) -> INPUT {
    let f = if down {
        KEYBD_EVENT_FLAGS(0)
    } else {
        KEYEVENTF_KEYUP
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: f,
                time: 0,
                dwExtraInfo: INJECT_MAGIC,
            },
        },
    }
}

/// Absolute move in virtual-desktop coordinates.
pub fn move_abs(x: i32, y: i32) -> INPUT {
    let (vx, vy, cx, cy) = virtual_desktop();
    mouse_input(
        norm(x, vx, cx),
        norm(y, vy, cy),
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )
}

/// Inject the hook-health probe event: an absolute move to the current cursor
/// position tagged `PROBE_MAGIC`.
///
/// Note: a `(0, 0)` relative `MOUSEEVENTF_MOVE` is discarded by `win32k` as a
/// zero-delta no-op before `WH_MOUSE_LL` runs, whereas `MOUSEEVENTF_MOVE |
/// MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` to the current cursor
/// coordinates always traverses `WH_MOUSE_LL` (and `mouse_inner` swallows
/// `PROBE_MAGIC` events before they reach the desktop).
///
/// Returns `false` if `GetCursorPos` or `SendInput` failed (e.g. UIPI when an
/// elevated window holds focus, or secure desktop), in which case the probe is
/// inconclusive rather than proof of a dead hook.
pub fn probe() -> bool {
    let Some((x, y)) = cursor_pos() else {
        return false;
    };
    let mut i = move_abs(x, y);
    i.Anonymous.mi.dwExtraInfo = PROBE_MAGIC;
    send(&[i]) == 1
}

pub fn button_flags(btn: i32, down: bool) -> MOUSE_EVENT_FLAGS {
    match (btn, down) {
        (1, true) => MOUSEEVENTF_LEFTDOWN,
        (1, false) => MOUSEEVENTF_LEFTUP,
        (2, true) => MOUSEEVENTF_RIGHTDOWN,
        (2, false) => MOUSEEVENTF_RIGHTUP,
        (3, true) => MOUSEEVENTF_MIDDLEDOWN,
        (3, false) => MOUSEEVENTF_MIDDLEUP,
        (4, true) | (5, true) => MOUSEEVENTF_XDOWN,
        (4, false) | (5, false) => MOUSEEVENTF_XUP,
        _ => MOUSE_EVENT_FLAGS(0),
    }
}

fn button_data(btn: i32) -> u32 {
    match btn {
        4 => 1, // XBUTTON1
        5 => 2, // XBUTTON2
        _ => 0,
    }
}

/// Inject one received event (`receive` side). Returns what was injected so
/// the caller can track held keys/buttons.
pub fn inject_event(ev: &Ev) {
    match ev.kind {
        EV_MOVE => {
            send(&[move_abs(ev.x, ev.y)]);
        }
        EV_BUTTON => {
            let down = ev.flags & FLAG_UP == 0;
            let inputs = [
                move_abs(ev.x, ev.y),
                mouse_input(0, 0, button_data(ev.data), button_flags(ev.data, down)),
            ];
            send(&inputs);
        }
        EV_WHEEL => {
            send(&[mouse_input(0, 0, ev.data as u32, MOUSEEVENTF_WHEEL)]);
        }
        EV_HWHEEL => {
            send(&[mouse_input(0, 0, ev.data as u32, MOUSEEVENTF_HWHEEL)]);
        }
        EV_KEY => {
            let down = ev.flags & FLAG_UP == 0;
            send(&[key_input_scan(ev.scan, ev.flags & FLAG_EXT != 0, down)]);
        }
        _ => {}
    }
}

/// Release a held key or button on the receive side (invariant I3).
pub fn release_key(scan: u16, ext: bool) {
    send(&[key_input_scan(scan, ext, false)]);
}

pub fn release_button(btn: i32) {
    send(&[mouse_input(
        0,
        0,
        button_data(btn),
        button_flags(btn, false),
    )]);
}

pub fn cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    // SAFETY: pt is a valid out-pointer.
    match unsafe { GetCursorPos(&mut pt) } {
        Ok(()) => Some((pt.x, pt.y)),
        Err(_) => None,
    }
}

// --------------------------------------------------------------------------
// inject --x --y / inject --grid
// --------------------------------------------------------------------------

pub fn run_inject_point(x: i32, y: i32) -> i32 {
    let (vx, vy, cx, cy) = virtual_desktop();
    println!("virtual desktop: origin ({vx},{vy}) size {cx}x{cy}");
    send(&[move_abs(x, y)]);
    thread::sleep(Duration::from_millis(5));
    match cursor_pos() {
        Some((ax, ay)) => {
            let dx = ax - x;
            let dy = ay - y;
            let verdict = if dx == 0 && dy == 0 { "EXACT" } else { "OFF" };
            println!("target ({x},{y}) -> landed ({ax},{ay}) delta ({dx},{dy}) [{verdict}]");
            0
        }
        None => {
            eprintln!("GetCursorPos failed after injection");
            1
        }
    }
}

fn push_unique(pts: &mut Vec<(i32, i32)>, p: (i32, i32)) {
    if !pts.contains(&p) {
        pts.push(p);
    }
}

pub fn run_inject_grid() -> i32 {
    let orig_cursor = cursor_pos();
    let (sm_x, sm_y, sm_cx, sm_cy) = sm_virtual_desktop();
    let mons = enumerate_monitors();
    let (vx, vy, cx, cy) = virtual_desktop();
    println!(
        "SM_*VIRTUALSCREEN : origin ({sm_x},{sm_y}) size {sm_cx}x{sm_cy} ({})",
        if (sm_x, sm_y, sm_cx, sm_cy) == (vx, vy, cx, cy) {
            "matches EnumDisplayMonitors union"
        } else {
            "MISMATCH vs EnumDisplayMonitors — system-DPI virtualized!"
        }
    );
    println!("physical union    : origin ({vx},{vy}) size {cx}x{cy}");
    let mut mon_area_sum: i64 = 0;
    for (idx, m) in mons.iter().enumerate() {
        let mw = m.right - m.left;
        let mh = m.bottom - m.top;
        mon_area_sum += mw as i64 * mh as i64;
        println!(
            "  monitor #{idx} {}{}: rcMonitor ({},{})..({},{}) size {mw}x{mh} dpi {}x{}",
            m.name,
            if m.primary { " [primary]" } else { "" },
            m.left,
            m.top,
            m.right,
            m.bottom,
            m.dpi_x,
            m.dpi_y,
        );
    }
    let union_area = cx as i64 * cy as i64;
    if !mons.is_empty() && mon_area_sum < union_area {
        println!(
            "  NOTE: non-rectangular monitor layout — {} px^2 of bounding-box dead space;",
            union_area - mon_area_sum
        );
        println!("        generating in-bounds targets per monitor rcMonitor.");
    }
    if vx >= 0 && vy >= 0 {
        println!("NOTE: origin is ({vx},{vy}) — single monitor or secondaries to the");
        println!("      right/bottom only. Negative-coordinate coverage needs a");
        println!("      monitor left of or above the primary. MANUAL gap.");
    }

    // Optional raw-input sink so physical mouse jitter during readback is
    // flagged instead of misattributed to SendInput inaccuracy.
    let raw_guard = crate::raw::spawn().ok();
    drain(&RAW_RING);

    // Build in-bounds test points inside each actual monitor's rcMonitor.
    let mut points: Vec<(i32, i32)> = Vec::new();
    if mons.is_empty() {
        for &p in &[
            (vx, vy),
            (vx + cx - 1, vy),
            (vx, vy + cy - 1),
            (vx + cx - 1, vy + cy - 1),
            (vx + 1, vy + 1),
            (vx + cx - 2, vy + cy - 2),
        ] {
            push_unique(&mut points, p);
        }
        for fy in [0.1f64, 0.5, 0.9] {
            for fx in [0.1f64, 0.5, 0.9] {
                push_unique(
                    &mut points,
                    (vx + (cx as f64 * fx) as i32, vy + (cy as f64 * fy) as i32),
                );
            }
        }
    } else {
        for m in &mons {
            let mw = m.right - m.left;
            let mh = m.bottom - m.top;
            if mw <= 0 || mh <= 0 {
                continue;
            }
            for &p in &[
                (m.left, m.top),
                (m.right - 1, m.top),
                (m.left, m.bottom - 1),
                (m.right - 1, m.bottom - 1),
            ] {
                push_unique(&mut points, p);
            }
            if mw >= 4 && mh >= 4 {
                for &p in &[
                    (m.left + 1, m.top + 1),
                    (m.right - 2, m.top + 1),
                    (m.left + 1, m.bottom - 2),
                    (m.right - 2, m.bottom - 2),
                ] {
                    push_unique(&mut points, p);
                }
            }
            for fy in [0.1f64, 0.5, 0.9] {
                for fx in [0.1f64, 0.5, 0.9] {
                    push_unique(
                        &mut points,
                        (
                            m.left + (mw as f64 * fx) as i32,
                            m.top + (mh as f64 * fy) as i32,
                        ),
                    );
                }
            }
        }
    }

    println!();
    println!("in-bounds monitor grid ({} points):", points.len());
    let mut exact = 0u32;
    let mut total = 0u32;
    let mut max_err = 0i32;
    let mut raw_contaminated = 0u32;
    for &(x, y) in &points {
        let mut pos = None;
        let mut phys_moved = false;
        for attempt in 0..4 {
            drain(&RAW_RING);
            send(&[move_abs(x, y)]);
            thread::sleep(Duration::from_millis(2));
            pos = cursor_pos();
            phys_moved = drain(&RAW_RING)
                .iter()
                .any(|e| e.kind == EV_RAW_MOVE && (e.flags & FLAG_INJECTED == 0));
            if !phys_moved || pos == Some((x, y)) {
                break;
            }
            if attempt < 3 {
                thread::sleep(Duration::from_millis(15));
            }
        }
        if phys_moved {
            raw_contaminated += 1;
        }
        if let Some((ax, ay)) = pos {
            let err = (ax - x).abs().max((ay - y).abs());
            let verdict = if err == 0 {
                exact += 1;
                "EXACT"
            } else if phys_moved {
                "off (physical mouse moved during sample)"
            } else {
                "off "
            };
            max_err = max_err.max(err);
            println!("  ({x:>6},{y:>6}) -> ({ax:>6},{ay:>6})  err {err:>3}px  {verdict}");
            total += 1;
        } else {
            println!("  ({x:>6},{y:>6}) -> GetCursorPos failed");
        }
    }

    // Off-desktop clamp probes anchored on monitors touching the outer edges.
    let mut clamp_probes: Vec<((i32, i32), (i32, i32))> = Vec::new();
    if let Some(m) = mons.iter().find(|m| m.left == vx) {
        let my = m.top + (m.bottom - m.top) / 2;
        clamp_probes.push(((vx - 1, my), (vx, my)));
    } else {
        clamp_probes.push(((vx - 1, vy + cy / 2), (vx, vy + cy / 2)));
    }
    if let Some(m) = mons.iter().find(|m| m.right == vx + cx) {
        let my = m.top + (m.bottom - m.top) / 2;
        clamp_probes.push(((vx + cx, my), (vx + cx - 1, my)));
    } else {
        clamp_probes.push(((vx + cx, vy + cy / 2), (vx + cx - 1, vy + cy / 2)));
    }
    if let Some(m) = mons.iter().find(|m| m.top == vy) {
        let mx = m.left + (m.right - m.left) / 2;
        clamp_probes.push(((mx, vy - 1), (mx, vy)));
    } else {
        clamp_probes.push(((vx + cx / 2, vy - 1), (vx + cx / 2, vy)));
    }
    if let Some(m) = mons.iter().find(|m| m.bottom == vy + cy) {
        let mx = m.left + (m.right - m.left) / 2;
        clamp_probes.push(((mx, vy + cy), (mx, vy + cy - 1)));
    } else {
        clamp_probes.push(((vx + cx / 2, vy + cy), (vx + cx / 2, vy + cy - 1)));
    }

    println!();
    println!("off-desktop clamp probes ({} points):", clamp_probes.len());
    let mut clamp_ok = 0u32;
    for &((tx, ty), (ex, ey)) in &clamp_probes {
        let mut pos = None;
        for attempt in 0..4 {
            drain(&RAW_RING);
            send(&[move_abs(tx, ty)]);
            thread::sleep(Duration::from_millis(2));
            pos = cursor_pos();
            let phys = drain(&RAW_RING)
                .iter()
                .any(|e| e.kind == EV_RAW_MOVE && (e.flags & FLAG_INJECTED == 0));
            if !phys || pos == Some((ex, ey)) {
                break;
            }
            if attempt < 3 {
                thread::sleep(Duration::from_millis(15));
            }
        }
        if let Some((ax, ay)) = pos {
            let err = (ax - ex).abs().max((ay - ey).abs());
            if err == 0 {
                clamp_ok += 1;
            }
            println!(
                "  ({tx:>6},{ty:>6}) -> ({ax:>6},{ay:>6})  expected clamp ({ex},{ey})  {}",
                if err == 0 { "CLAMPED_OK" } else { "UNEXPECTED" }
            );
        }
    }

    // Direct formula check at (left+1, top+1) on the first monitor (or vx+1, vy+1).
    let (bx, by) = mons
        .first()
        .map(|m| (m.left + 1, m.top + 1))
        .unwrap_or((vx + 1, vy + 1));
    send(&[mouse_input(
        norm_legacy(bx, vx, cx),
        norm_legacy(by, vy, cy),
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )]);
    thread::sleep(Duration::from_millis(3));
    let legacy_landed = cursor_pos();
    send(&[move_abs(bx, by)]);
    thread::sleep(Duration::from_millis(3));
    let center_landed = cursor_pos();
    println!();
    println!(
        "normalisation check at ({bx},{by}): legacy 65535/(size-1) -> {legacy_landed:?}, pixel-centre ((p*65536+32768)/size) -> {center_landed:?}"
    );

    if let Some(r) = raw_guard {
        r.stop();
    }

    println!();
    println!(
        "grid summary: in-bounds {exact}/{total} exact (worst error {max_err}px{}), clamp {clamp_ok}/{} ok",
        if raw_contaminated > 0 {
            format!(", {raw_contaminated} samples had physical mouse motion")
        } else {
            String::new()
        },
        clamp_probes.len(),
    );

    // Restore cursor to where it started (or desktop centre).
    let (rx, ry) = orig_cursor.unwrap_or((vx + cx / 2, vy + cy / 2));
    unsafe {
        let _ = SetCursorPos(rx, ry);
    }
    0
}

// --------------------------------------------------------------------------
// inject-keys: battery of scan codes verified against the raw-input sink and
// the LL keyboard hook.
// --------------------------------------------------------------------------

struct Key {
    name: &'static str,
    scan: u16,
    ext: bool,
    vk: Option<u16>, // when Some, inject by virtual-key code instead
}

const BATTERY: &[Key] = &[
    Key {
        name: "letter A",
        scan: 0x1E,
        ext: false,
        vk: None,
    },
    Key {
        name: "letter Z",
        scan: 0x2C,
        ext: false,
        vk: None,
    },
    Key {
        name: "left shift",
        scan: 0x2A,
        ext: false,
        vk: None,
    },
    Key {
        name: "left ctrl",
        scan: 0x1D,
        ext: false,
        vk: None,
    },
    Key {
        name: "left alt",
        scan: 0x38,
        ext: false,
        vk: None,
    },
    Key {
        name: "right ctrl",
        scan: 0x1D,
        ext: true,
        vk: None,
    },
    Key {
        name: "right alt (AltGr)",
        scan: 0x38,
        ext: true,
        vk: None,
    },
    Key {
        name: "up arrow",
        scan: 0x48,
        ext: true,
        vk: None,
    },
    Key {
        name: "down arrow",
        scan: 0x50,
        ext: true,
        vk: None,
    },
    Key {
        name: "left arrow",
        scan: 0x4B,
        ext: true,
        vk: None,
    },
    Key {
        name: "right arrow",
        scan: 0x4D,
        ext: true,
        vk: None,
    },
    Key {
        name: "insert",
        scan: 0x52,
        ext: true,
        vk: None,
    },
    Key {
        name: "delete",
        scan: 0x53,
        ext: true,
        vk: None,
    },
    Key {
        name: "home",
        scan: 0x47,
        ext: true,
        vk: None,
    },
    Key {
        name: "end",
        scan: 0x4F,
        ext: true,
        vk: None,
    },
    Key {
        name: "page up",
        scan: 0x49,
        ext: true,
        vk: None,
    },
    Key {
        name: "page down",
        scan: 0x51,
        ext: true,
        vk: None,
    },
    Key {
        name: "numpad enter",
        scan: 0x1C,
        ext: true,
        vk: None,
    },
    Key {
        name: "numpad /",
        scan: 0x35,
        ext: true,
        vk: None,
    },
    Key {
        name: "numpad 7",
        scan: 0x47,
        ext: false,
        vk: None,
    },
    Key {
        name: "apps/menu",
        scan: 0x5D,
        ext: true,
        vk: None,
    },
    Key {
        name: "print screen",
        scan: 0x37,
        ext: true,
        vk: None,
    },
    Key {
        name: "pause (scan+ext)",
        scan: 0x45,
        ext: true,
        vk: None,
    },
    Key {
        name: "numlock (0x45)",
        scan: 0x45,
        ext: false,
        vk: None,
    },
    Key {
        name: "pause (vk only)",
        scan: 0,
        ext: false,
        vk: Some(0x13),
    },
    Key {
        name: "media next",
        scan: 0x19,
        ext: true,
        vk: None,
    },
    Key {
        name: "media play/pause",
        scan: 0x22,
        ext: true,
        vk: None,
    },
    Key {
        name: "volume mute",
        scan: 0x20,
        ext: true,
        vk: None,
    },
    Key {
        name: "volume down",
        scan: 0x2E,
        ext: true,
        vk: None,
    },
    Key {
        name: "volume up",
        scan: 0x30,
        ext: true,
        vk: None,
    },
    Key {
        name: "browser back",
        scan: 0x6A,
        ext: true,
        vk: None,
    },
];

fn drain(ring: &Ring) -> Vec<Ev> {
    let mut out = Vec::new();
    while let Some(ev) = ring.pop() {
        out.push(ev);
    }
    out
}

/// Table cell: was a down/up pair seen?
fn dnup(d: Option<bool>, u: Option<bool>) -> String {
    format!(
        "{}/{}",
        if d.is_some() { "y" } else { "-" },
        if u.is_some() { "y" } else { "-" }
    )
}

/// Table cell: was the event seen with the expected ext flag?
fn mark(m: Option<bool>, want_ext: bool) -> String {
    match m {
        None => "miss".to_string(),
        Some(ext) if ext == want_ext => "ok".to_string(),
        Some(ext) => format!("ext?{}", ext as u8),
    }
}

/// Does `evs` contain a make (down) event matching scan, and what ext flag?
fn find_key(evs: &[Ev], kind: u8, scan: u16, up: bool) -> Option<bool> {
    evs.iter()
        .filter(|e| e.kind == kind && e.scan == scan && ((e.flags & FLAG_UP != 0) == up))
        .map(|e| e.flags & FLAG_EXT != 0)
        .next()
}

/// Same but matching on the virtual-key code carried in `data` — used for
/// vk-injected entries where the OS assigns the scan code.
fn find_vk(evs: &[Ev], kind: u8, vk: u16, up: bool) -> Option<bool> {
    evs.iter()
        .filter(|e| e.kind == kind && e.data == vk as i32 && ((e.flags & FLAG_UP != 0) == up))
        .map(|e| e.flags & FLAG_EXT != 0)
        .next()
}

pub fn run_inject_keys() -> i32 {
    println!("inject-keys: recording via LL keyboard hook + raw-input sink.");
    println!("NOTE: injected keys also reach the focused app. The battery types");
    println!("      letters into whatever has focus — leave a scratch window (or");
    println!("      this console) focused. Media/Win keys act for real.");
    let hook = match crate::hooks::spawn() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("hook thread: {e}");
            return 1;
        }
    };
    let raw = match crate::raw::spawn() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("raw thread: {e}");
            hook.stop();
            return 1;
        }
    };
    thread::sleep(Duration::from_millis(300));
    drain(&HOOK_RING);
    drain(&RAW_RING);

    println!();
    println!("| key | scan | ext | hook dn/up | hook ext | raw dn/up | raw ext |");
    println!("|-----|------|-----|------------|----------|-----------|---------|");
    for k in BATTERY {
        let inputs: Vec<INPUT> = match k.vk {
            Some(vk) => vec![key_input_vk(vk, true), key_input_vk(vk, false)],
            None => vec![
                key_input_scan(k.scan, k.ext, true),
                key_input_scan(k.scan, k.ext, false),
            ],
        };
        send(&inputs);
        thread::sleep(Duration::from_millis(30));
        let hook_evs = drain(&HOOK_RING);
        let raw_evs = drain(&RAW_RING);

        let (hook_dn, hook_up, raw_dn, raw_up) = match k.vk {
            Some(vk) => (
                find_vk(&hook_evs, EV_KEY, vk, false),
                find_vk(&hook_evs, EV_KEY, vk, true),
                find_vk(&raw_evs, EV_RAW_KEY, vk, false),
                find_vk(&raw_evs, EV_RAW_KEY, vk, true),
            ),
            None => (
                find_key(&hook_evs, EV_KEY, k.scan, false),
                find_key(&hook_evs, EV_KEY, k.scan, true),
                find_key(&raw_evs, EV_RAW_KEY, k.scan, false),
                find_key(&raw_evs, EV_RAW_KEY, k.scan, true),
            ),
        };

        let mark = |m: Option<bool>, want_ext: bool| match m {
            None => "miss".to_string(),
            Some(ext) => {
                if k.vk.is_some() || ext == want_ext {
                    "ok".to_string()
                } else {
                    format!("ext?{}", ext as u8)
                }
            }
        };
        let dnup = |d: Option<bool>, u: Option<bool>| {
            format!(
                "{}/{}",
                if d.is_some() { "y" } else { "-" },
                if u.is_some() { "y" } else { "-" }
            )
        };
        println!(
            "| {} | 0x{:02X} | {} | {} | {} | {} | {} |",
            k.name,
            k.scan,
            k.ext,
            dnup(hook_dn, hook_up),
            mark(hook_dn, k.ext),
            dnup(raw_dn, raw_up),
            mark(raw_dn, k.ext),
        );
        if k.name == "apps/menu" {
            // Undo the menu popup if one opened.
            send(&[
                key_input_scan(0x01, false, true),
                key_input_scan(0x01, false, false),
            ]);
            thread::sleep(Duration::from_millis(60));
            drain(&HOOK_RING);
            drain(&RAW_RING);
        }
    }

    // Left Windows key last: opens Start — send it, then Esc to close.
    for down in [true, false] {
        send(&[key_input_scan(0x5B, true, down)]);
    }
    thread::sleep(Duration::from_millis(300));
    send(&[
        key_input_scan(0x01, false, true),
        key_input_scan(0x01, false, false),
    ]); // Esc
    thread::sleep(Duration::from_millis(100));
    let hook_evs = drain(&HOOK_RING);
    let raw_evs = drain(&RAW_RING);
    println!(
        "| left win | 0x5B | true | {} | {} | {} | {} |",
        dnup(
            find_key(&hook_evs, EV_KEY, 0x5B, false),
            find_key(&hook_evs, EV_KEY, 0x5B, true)
        ),
        mark(find_key(&hook_evs, EV_KEY, 0x5B, false), true),
        dnup(
            find_key(&raw_evs, EV_RAW_KEY, 0x5B, false),
            find_key(&raw_evs, EV_RAW_KEY, 0x5B, true)
        ),
        mark(find_key(&raw_evs, EV_RAW_KEY, 0x5B, false), true),
    );

    // AltGr sequence: LCtrl + RAlt(ext) + A — does the receiver see a chord?
    println!();
    println!("AltGr sequence (LCtrl dn, RAlt dn, A dn/up, RAlt up, LCtrl up):");
    send(&[
        key_input_scan(0x1D, false, true),
        key_input_scan(0x38, true, true),
        key_input_scan(0x1E, false, true),
        key_input_scan(0x1E, false, false),
        key_input_scan(0x38, true, false),
        key_input_scan(0x1D, false, false),
    ]);
    thread::sleep(Duration::from_millis(60));
    let evs = drain(&HOOK_RING);
    for e in evs.iter().filter(|e| e.kind == EV_KEY) {
        println!(
            "  hook saw scan 0x{:02X} {}{}",
            e.scan,
            if e.flags & FLAG_UP != 0 {
                "up  "
            } else {
                "down"
            },
            if e.flags & FLAG_EXT != 0 { " ext" } else { "" },
        );
    }

    let (hc, ha, hp, hm) = KBD_TIMING.snapshot();
    println!();
    println!("kbd hook during test: n={hc} avg={ha}us p99={hp}us max={hm}us");
    hook.stop();
    raw.stop();
    0
}

#[cfg(test)]
mod tests {
    use super::{norm, norm_legacy};

    /// `win32k` converts normalised coordinate `n` (`0..=65535`) back to pixel
    /// `origin + ((n * size) >> 16)`.
    fn win32k_pixel(n: i32, origin: i32, size: i32) -> i32 {
        origin + (((n as i64 * size as i64) >> 16) as i32)
    }

    #[test]
    fn norm_roundtrips_every_pixel_across_common_and_odd_desktop_sizes() {
        for &(origin, size) in &[
            (0, 1),
            (0, 2),
            (0, 1080),
            (0, 1081),
            (0, 1440),
            (0, 1600),
            (0, 1920),
            (0, 2560),
            (0, 3840),
            (-1920, 3840),
            (-2560, 6400),
            (0, 7680),
        ] {
            for p in 0..size {
                let v = origin + p;
                let n = norm(v, origin, size);
                assert!(
                    (0..=65535).contains(&n),
                    "n={n} out of range for v={v} origin={origin} size={size}"
                );
                assert_eq!(
                    win32k_pixel(n, origin, size),
                    v,
                    "pixel roundtrip mismatch at v={v} (origin={origin}, size={size}, n={n})"
                );
            }
            // Out-of-bounds clamp behaviour.
            assert_eq!(
                win32k_pixel(norm(origin - 10, origin, size), origin, size),
                origin
            );
            assert_eq!(
                win32k_pixel(norm(origin + size + 10, origin, size), origin, size),
                origin + size - 1
            );
        }
    }

    #[test]
    fn legacy_norm_exhibits_bucket_undershoot_at_x_eq_1_on_1920() {
        // Demonstrates why (v - origin) * 65535 / (size - 1) landed at x=0
        // when targeting x=1 on a 1920-wide desktop: n=34, 34*1920 = 65280 < 65536.
        let n_old = norm_legacy(1, 0, 1920);
        assert_eq!(n_old, 34);
        assert_eq!(win32k_pixel(n_old, 0, 1920), 0);

        let n_new = norm(1, 0, 1920);
        assert_eq!(n_new, 51);
        assert_eq!(win32k_pixel(n_new, 0, 1920), 1);
    }

    #[test]
    fn norm_handles_extreme_i32_bounds_without_overflow() {
        assert_eq!(norm(i32::MIN, i32::MAX, 1920), 0);
        assert_eq!(norm(i32::MAX, i32::MIN, 1920), 65535);
        assert_eq!(norm(i32::MAX, i32::MAX - 10, 20), 34406);
        assert_eq!(norm_legacy(i32::MIN, i32::MAX, 1920), 0);
        assert_eq!(norm_legacy(i32::MAX, i32::MIN, 1920), 65535);
    }
}
