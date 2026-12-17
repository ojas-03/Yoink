//! SendInput-based injection and the measurement commands built on it:
//! `inject`, `inject --grid` and `inject-keys`.

use std::mem::size_of;
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SetCursorPos, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::ringbuf::Ring;
use crate::state::*;

/// (origin_x, origin_y, width, height) of the virtual desktop in physical
/// pixels. Origin can be negative with a secondary monitor left/above.
pub fn virtual_desktop() -> (i32, i32, i32, i32) {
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

/// Virtual-desktop pixel -> SendInput normalised coordinate (0..=65535 over
/// the whole virtual desktop, requires VIRTUALDESK flag).
fn norm(v: i32, origin: i32, size: i32) -> i32 {
    if size <= 1 {
        return 0;
    }
    let n = ((v - origin) as i64 * 65535 + (size - 1) as i64 / 2) / (size - 1) as i64;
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

/// Relative (probe) move — used by hook-health.
fn move_rel_probe(dx: i32, dy: i32) -> INPUT {
    let mut i = mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE);
    i.Anonymous.mi.dwExtraInfo = PROBE_MAGIC;
    i
}

/// Inject the hook-health probe event: a 0,0 relative move tagged
/// PROBE_MAGIC so the mouse hook can ack it without side effects.
pub fn probe() {
    send(&[move_rel_probe(0, 0)]);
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
    thread::sleep(Duration::from_millis(50));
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

pub fn run_inject_grid() -> i32 {
    let (vx, vy, cx, cy) = virtual_desktop();
    println!("virtual desktop: origin ({vx},{vy}) size {cx}x{cy}");
    if vx >= 0 && vy >= 0 {
        println!("NOTE: origin is (0,0) — single monitor or secondaries to the");
        println!("      right/bottom only. Negative-coordinate coverage needs a");
        println!("      monitor left of or above the primary. MANUAL gap.");
    }
    let mut points: Vec<(i32, i32)> = vec![
        (vx, vy),
        (vx + cx - 1, vy),
        (vx, vy + cy - 1),
        (vx + cx - 1, vy + cy - 1),
        (vx + cx / 2, vy + cy / 2),
    ];
    for fy in [0.1f64, 0.5, 0.9] {
        for fx in [0.1f64, 0.5, 0.9] {
            points.push((vx + (cx as f64 * fx) as i32, vy + (cy as f64 * fy) as i32));
        }
    }
    // Off-desktop probes: expect the OS to clamp to the nearest edge.
    points.push((vx - 1, vy + cy / 2));
    points.push((vx + cx, vy + cy / 2));
    points.push((vx + cx / 2, vy - 1));
    points.push((vx + cx / 2, vy + cy));

    let mut exact = 0u32;
    let mut total = 0u32;
    let mut max_err = 0i32;
    for (x, y) in &points {
        send(&[move_abs(*x, *y)]);
        thread::sleep(Duration::from_millis(40));
        if let Some((ax, ay)) = cursor_pos() {
            let err = (ax - x).abs().max((ay - y).abs());
            let verdict = if err == 0 {
                exact += 1;
                "EXACT"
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
    println!("grid: {exact}/{total} landed exactly, worst error {max_err}px");
    // Leave the cursor somewhere sensible.
    unsafe {
        let _ = SetCursorPos(vx + cx / 2, vy + cy / 2);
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
