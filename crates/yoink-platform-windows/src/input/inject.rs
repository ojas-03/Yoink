//! [`InputInjector`] for Windows: `SendInput` only (phase-3 §1.5).
//!
//! Absolute moves go out as `MOUSEEVENTF_ABSOLUTE |
//! MOUSEEVENTF_VIRTUALDESK` normalised by [`norm`]'s pixel-centre
//! buckets — the formula the s1-input spike proved round-trips every
//! pixel, unlike the legacy `* 65535 / size` that mislanded the far
//! edge. A mapped point is first clamped into its containing monitor's
//! `rcMonitor` (off-monitor points clamp to the nearest monitor); the
//! normalisation denominator stays the whole virtual desktop.
//!
//! Keys go through `KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY`; the
//! `wVk` path serves the keys scancodes cannot express ([`VK_FALLBACK`]
//! — Pause and the consumer/media range).
//!
//! Every injected `INPUT.dwExtraInfo` is [`INJECT_MAGIC`] so capture
//! ignores our own events. Held keys/buttons are tracked for
//! [`InputInjector::release_all`] (I3, which must not fail), and held
//! keys are mirrored to the [`HeldKeyJournal`] file (I10) — swept and
//! released on construction, so a killed process cannot strand them.
//!
//! The event→`INPUT` planning half is pure (`Out` records); the only OS
//! call is [`send_all`]'s `SendInput` — it inserts and returns a count,
//! never waits, and `0` maps to [`InputError::Blocked`] (secure desktop
//! / UIPI, the §1.7 `Fault` path).

use std::collections::BTreeSet;
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Foundation::{GetLastError, LPARAM, POINT, RECT, TRUE};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_SWAPBUTTON,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows::core::BOOL;

use yoink_layout::{PxPoint, PxRect};
use yoink_platform::{HeldKey, HeldState, InputError, InputEvent, InputInjector, MouseButton};

use super::journal::{BUTTON_KEYS, HeldKeyJournal};
use super::state::INJECT_MAGIC;
use super::state::{self, STATE};

/// Virtual-key codes sent through the `wVk` path even when the event
/// carries a scan code: `KEYEVENTF_SCANCODE` cannot express them. `0x13`
/// is `VK_PAUSE` (its make code is the E1-prefixed two-part sequence);
/// `0xA6..=0xB7` is the consumer range — browser, volume, media
/// transport and app-launch keys — which some devices only ever report
/// by vk.
const VK_FALLBACK: &[u16] = &[
    0x13, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xab, 0xac, 0xad, 0xae, 0xaf, 0xb0, 0xb1, 0xb2, 0xb3, 0xb4,
    0xb5, 0xb6, 0xb7,
];

/// One `INPUT` to send, before `dwExtraInfo`/`time` are stamped: a
/// plain `Copy` record so event→inputs planning stays free of OS types
/// it cannot be distinguished from — and unit-testable headless.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Out {
    /// A `MOUSEINPUT`.
    Mouse {
        /// `dx`: normalised for absolute moves, raw pixels for deltas.
        dx: i32,
        /// `dy`.
        dy: i32,
        /// `mouseData`: wheel delta or XBUTTON id.
        data: u32,
        /// `dwFlags`.
        flags: MOUSE_EVENT_FLAGS,
    },
    /// A `KEYBDINPUT`.
    Key {
        /// `wVk`: nonzero only on the vk path.
        vk: u16,
        /// `wScan`: nonzero only on the scancode path.
        scan: u16,
        /// `dwFlags`.
        flags: KEYBD_EVENT_FLAGS,
    },
}

impl Out {
    /// The `INPUT` for this record, stamped with [`INJECT_MAGIC`] (so T2
    /// capture ignores it) and `time` 0 (the OS supplies the timestamp).
    fn to_input(self) -> INPUT {
        match self {
            Out::Mouse {
                dx,
                dy,
                data,
                flags,
            } => INPUT {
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
            },
            Out::Key { vk, scan, flags } => INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        wScan: scan,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: INJECT_MAGIC,
                    },
                },
            },
        }
    }
}

/// One monitor's `rcMonitor`, or their union — `right`/`bottom`
/// EXCLUSIVE, the Win32 convention `PxRect::contains` does not share.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Bounds {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Bounds {
    /// `(x, y)` lies inside the rect: `left`/`top` inclusive,
    /// `right`/`bottom` exclusive.
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    /// `right - left`; `0` on a degenerate rect.
    fn width(&self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    /// `bottom - top`; `0` on a degenerate rect.
    fn height(&self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    /// `(x, y)` clamped into the rect's valid pixel range — `right - 1`
    /// and `bottom - 1` are the last pixels, `rcMonitor` being
    /// exclusive.
    fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        let cx = if self.width() > 0 {
            x.clamp(self.left, self.right - 1)
        } else {
            self.left
        };
        let cy = if self.height() > 0 {
            y.clamp(self.top, self.bottom - 1)
        } else {
            self.top
        };
        (cx, cy)
    }

    /// Squared pixel distance to the rect's nearest valid pixel — `0`
    /// when inside — the "nearest monitor" metric.
    fn dist_sq(&self, x: i32, y: i32) -> i64 {
        let dx = if x < self.left {
            i64::from(self.left) - i64::from(x)
        } else if x >= self.right {
            i64::from(x) - i64::from(self.right) + 1
        } else {
            0
        };
        let dy = if y < self.top {
            i64::from(self.top) - i64::from(y)
        } else if y >= self.bottom {
            i64::from(y) - i64::from(self.bottom) + 1
        } else {
            0
        };
        dx * dx + dy * dy
    }
}

/// The bounding box of `rects`, or `None` when empty.
fn union_bounds(rects: &[Bounds]) -> Option<Bounds> {
    let mut iter = rects.iter();
    let mut u = *iter.next()?;
    for b in iter {
        u.left = u.left.min(b.left);
        u.top = u.top.min(b.top);
        u.right = u.right.max(b.right);
        u.bottom = u.bottom.max(b.bottom);
    }
    Some(u)
}

/// Virtual-desktop pixel -> SendInput normalised coordinate (`0..=65535`
/// over the whole virtual desktop, requires `MOUSEEVENTF_VIRTUALDESK`).
///
/// `win32k` maps normalised coordinate `n` back to pixel
/// `origin + ((n * size) >> 16)` (`[0, 65536)` divided into `size`
/// equal-width buckets). Targeting the centre of pixel `v`'s bucket
/// lands cleanly inside it for every pixel, whereas the legacy
/// `(v - origin) * 65535 / (size - 1)` undershoots bucket boundaries
/// (the far-edge error at `3839` on a 3840-wide desk).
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

/// The §1.5 pre-normalisation clamp: a mapped point inside a monitor is
/// used as-is; an off-monitor point — dead space between staggered
/// monitors, or off the desktop entirely — clamps to the nearest
/// monitor's `rcMonitor`. With no monitors at all the desktop union is
/// the only bound.
fn clamp_point(x: i32, y: i32, monitors: &[Bounds], desktop: Bounds) -> (i32, i32) {
    if monitors.iter().any(|b| b.contains(x, y)) {
        return (x, y);
    }
    match monitors.iter().min_by_key(|b| b.dist_sq(x, y)) {
        Some(b) => b.clamp(x, y),
        None => desktop.clamp(x, y),
    }
}

/// Whether `vk` must go out through the `wVk` path ([`VK_FALLBACK`]).
fn vk_needs_fallback(vk: u16) -> bool {
    VK_FALLBACK.contains(&vk)
}

/// The `Out` for a key transition: scancode path whenever `scan_code`
/// is usable, `wVk` for [`VK_FALLBACK`] keys and `scan_code == 0`
/// (vk-only) events. `None` when nothing was supplied — such events are
/// a wire decode violation upstream and inject nothing.
fn key_out(scan_code: u16, vk: u16, extended: bool, down: bool) -> Option<Out> {
    if scan_code != 0 && !vk_needs_fallback(vk) {
        let mut flags = KEYEVENTF_SCANCODE;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        Some(Out::Key {
            vk: 0,
            scan: scan_code,
            flags,
        })
    } else if vk != 0 {
        // The vk path drops `extended`: today's `VK_FALLBACK` keys
        // (Pause, media) don't need EXTENDEDKEY. If the table grows to
        // cover keys that do, thread the flag through here.
        Some(Out::Key {
            vk,
            scan: 0,
            flags: if down {
                KEYBD_EVENT_FLAGS(0)
            } else {
                KEYEVENTF_KEYUP
            },
        })
    } else {
        None
    }
}

/// Where a button is on the mouse. For whoever has them `swapped` Windows
/// does that to injected ones too, while the hook tells the button that the
/// programs get.
fn on_the_mouse(button: MouseButton, swapped: bool) -> MouseButton {
    match button {
        MouseButton::Left if swapped => MouseButton::Right,
        MouseButton::Right if swapped => MouseButton::Left,
        as_it_is => as_it_is,
    }
}

fn buttons_are_swapped() -> bool {
    // SAFETY: a plain getter.
    unsafe { GetSystemMetrics(SM_SWAPBUTTON) != 0 }
}

/// When a button was released last, in [`state::now_ms`].
static RELEASED: AtomicU64 = AtomicU64::new(0);

fn note_release() {
    RELEASED.store(state::now_ms().max(1), Ordering::SeqCst);
}

/// Whether Yoink has released a button within the last `ms`.
pub(crate) fn has_released(ms: u64) -> bool {
    let last = RELEASED.load(Ordering::SeqCst);
    last != 0 && state::now_ms().saturating_sub(last) <= ms
}

/// Whether Windows says that this button is down.
pub(crate) fn is_down(button: MouseButton) -> bool {
    let button = on_the_mouse(button, buttons_are_swapped());
    let key = BUTTON_KEYS.iter().find(|(b, _)| *b == button);
    // SAFETY: a plain getter.
    key.is_some_and(|(_, vk)| unsafe { GetAsyncKeyState(i32::from(*vk)) } < 0)
}

/// The `Out` for a button transition: `X1`/`X2` go out as
/// `MOUSEEVENTF_X*` with the `XBUTTON` id in `mouseData`.
fn button_out(button: MouseButton, down: bool) -> Out {
    let button = on_the_mouse(button, buttons_are_swapped());
    let (flags, data) = match (button, down) {
        (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
        (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
        (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
        (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
        (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
        (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
        (MouseButton::X1, true) => (MOUSEEVENTF_XDOWN, 1),
        (MouseButton::X1, false) => (MOUSEEVENTF_XUP, 1),
        (MouseButton::X2, true) => (MOUSEEVENTF_XDOWN, 2),
        (MouseButton::X2, false) => (MOUSEEVENTF_XUP, 2),
    };
    Out::Mouse {
        dx: 0,
        dy: 0,
        data,
        flags,
    }
}

/// The `Out` for an absolute move: clamped into the monitor set first,
/// then normalised against the whole virtual desktop.
fn move_out(x: i32, y: i32, monitors: &[Bounds], desktop: Bounds) -> Out {
    let (cx, cy) = clamp_point(x, y, monitors, desktop);
    Out::Mouse {
        dx: norm(cx, desktop.left, desktop.width()),
        dy: norm(cy, desktop.top, desktop.height()),
        data: 0,
        flags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    }
}

/// The `SendInput` batch for `event`: a button transition moves the
/// cursor to the captured position first (spec §3.6); a wheel event
/// emits one input per nonzero axis; a `Key` with neither scancode nor
/// vk plans nothing.
fn plan_event(event: &InputEvent, monitors: &[Bounds], desktop: Bounds) -> Vec<Out> {
    match *event {
        InputEvent::MouseMove { x, y } => vec![move_out(x, y, monitors, desktop)],
        InputEvent::MouseDelta { dx, dy } => vec![Out::Mouse {
            dx,
            dy,
            data: 0,
            flags: MOUSEEVENTF_MOVE,
        }],
        InputEvent::MouseButton { button, down, x, y } => {
            vec![move_out(x, y, monitors, desktop), button_out(button, down)]
        }
        InputEvent::Wheel { dx, dy } => {
            let mut outs = Vec::with_capacity(2);
            if dy != 0 {
                outs.push(Out::Mouse {
                    dx: 0,
                    dy: 0,
                    data: dy as u32,
                    flags: MOUSEEVENTF_WHEEL,
                });
            }
            if dx != 0 {
                outs.push(Out::Mouse {
                    dx: 0,
                    dy: 0,
                    data: dx as u32,
                    flags: MOUSEEVENTF_HWHEEL,
                });
            }
            outs
        }
        InputEvent::Key {
            scan_code,
            vk,
            extended,
            down,
        } => key_out(scan_code, vk, extended, down).into_iter().collect(),
    }
}

/// Maps a `SendInput` return: `0` means the OS refused to insert any
/// events — a secure desktop or UIPI is in the way
/// ([`InputError::Blocked`], the §1.7 `Fault` path); a full insert is
/// `Ok`; a short count surfaces the OS error.
fn send_result(sent: u32, expected: usize, os_code: u32) -> Result<(), InputError> {
    if sent == 0 {
        Err(InputError::Blocked)
    } else if sent as usize == expected {
        Ok(())
    } else {
        Err(InputError::Os(os_code))
    }
}

/// Sends one `Out` batch. `SendInput` inserts and returns a count — it
/// never waits for delivery.
fn send_all(outs: &[Out]) -> Result<(), InputError> {
    if outs.is_empty() {
        return Ok(());
    }
    let inputs: Vec<INPUT> = outs.iter().map(|o| o.to_input()).collect();
    // SAFETY: `inputs` is a valid slice for the duration of the call.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    // SAFETY: `GetLastError` only reads thread-local state; it must be
    // read before any other OS call replaces it.
    let code = unsafe { GetLastError() }.0;
    send_result(sent, outs.len(), code)
}

/// Moves the cursor as a mouse would, and not with `SetCursorPos`: the hook hears of that
/// as of a movement of the own hand.
pub(crate) fn move_cursor(at: PxPoint) -> Result<(), InputError> {
    send_all(&[move_out(at.x, at.y, &[], sm_virtual_desktop())])
}

/// Presses or releases the left button wherever the cursor is.
pub(crate) fn left_button(down: bool) -> Result<(), InputError> {
    send_all(&[button_out(MouseButton::Left, down)])
}

/// The real cursor position in virtual-desktop pixels — the ground
/// truth for whether an injected move actually landed (§1.5). A
/// failure reads as `(0, 0)`, which only ever costs one eaten-move
/// count, never a verdict on its own.
fn real_cursor_pos() -> (i32, i32) {
    let mut pt = POINT::default();
    // SAFETY: `pt` is a live, writable POINT for the synchronous call.
    let _ = unsafe { GetCursorPos(&mut pt) };
    (pt.x, pt.y)
}

/// Consecutive absolute moves the cursor visibly never made before the
/// batch is declared eaten — the OS dropped injected input without
/// `SendInput` saying so (an elevated window's UIPI block; the docs say
/// neither the count nor `GetLastError` reports it). At the motion
/// datagram's rate eight misses land within ~50–250 ms — a local user
/// fighting the cursor produces *moved-elsewhere* reads, not a frozen
/// run, so this stays a genuine-block signal only.
const EATEN_MOVE_LIMIT: u32 = 8;

/// Positions closer than this count as the same read.
const MOVE_VERIFY_PX: i32 = 3;

/// `(left, top, right, bottom)` of the virtual desktop from
/// `GetSystemMetrics(SM_*VIRTUALSCREEN)` — the fallback when monitor
/// enumeration yields nothing.
fn sm_virtual_desktop() -> Bounds {
    // SAFETY: pure getters.
    unsafe {
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        Bounds {
            left,
            top,
            right: left + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: top + GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

/// `EnumDisplayMonitors` callback: pushes each monitor's `rcMonitor`
/// into the `Vec<Bounds>` behind `lparam`. Panics are caught and never
/// cross into the OS (I5); a panic aborts the enumeration and `refresh`
/// keeps whatever was collected.
unsafe extern "system" fn enum_monitor_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _clip: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `lparam` is the `&raw mut Vec<Bounds>` `refresh`
        // passed; it outlives the synchronous `EnumDisplayMonitors` call
        // and is accessed only through this pointer.
        let out = unsafe { &mut *(lparam.0 as *mut Vec<Bounds>) };
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `hmon` is a live monitor handle supplied by the
        // enumeration; `mi` is a live, writable `MONITORINFO` whose
        // `cbSize` was just set.
        if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
            let rc = mi.rcMonitor;
            out.push(Bounds {
                left: rc.left,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            });
        }
    })) {
        Ok(()) => TRUE,
        Err(_) => BOOL(0),
    }
}

/// The Win32 [`InputInjector`] (phase-3 §1.5): `SendInput` batches built
/// against the cached monitor bounds, held-key/button tracking for I3
/// and the I10 crash journal.
///
/// `Send` but not `Sync` per the trait: the engine's input path calls
/// it serially.
pub struct WinInputInjector {
    /// Monitor `rcMonitor`s (right/bottom exclusive) from the latest
    /// `refresh`/`set_monitors`.
    monitors: Vec<Bounds>,
    /// The union of `monitors` — the normalisation denominator — or the
    /// `SM_*VIRTUALSCREEN` fallback when no monitor is known.
    desktop: Bounds,
    /// Keys currently injected-down, for `release_all`/`held` (I3).
    /// Only `new()`-built injectors release held keys on `Drop`:
    /// `new_with` instances drive a stubbed `send`, so releasing
    /// through the real `send_all` would inject stray key-ups on the
    /// machine running the test.
    release_on_drop: bool,
    held_keys: BTreeSet<HeldKey>,
    /// Buttons currently injected-down.
    held_buttons: BTreeSet<MouseButton>,
    /// `state/held-keys` under the data dir (I10).
    journal: HeldKeyJournal,
    /// Cursor-position read-back — `GetCursorPos` in production,
    /// injected for tests.
    cursor_pos: Box<dyn FnMut() -> (i32, i32) + Send>,
    /// Consecutive injected absolute moves the cursor never made.
    eaten_moves: u32,
    /// Where the cursor sat when the frozen run started. A `before`
    /// that differs from it means the cursor moved between sends — it
    /// lags the injected stream (local contention), it is not eaten.
    eaten_anchor: Option<(i32, i32)>,
}

impl std::fmt::Debug for WinInputInjector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinInputInjector")
            .field("monitors", &self.monitors)
            .field("desktop", &self.desktop)
            .field("release_on_drop", &self.release_on_drop)
            .field("held_keys", &self.held_keys)
            .field("held_buttons", &self.held_buttons)
            .field("journal", &self.journal)
            .field("eaten_moves", &self.eaten_moves)
            .finish_non_exhaustive()
    }
}

impl WinInputInjector {
    /// An injector journalling under `data_dir`. A stale
    /// `state/held-keys` is swept first — a key-up is injected for every
    /// recorded key and the file removed (I10, "killed mid-session left
    /// keys held") — then monitor bounds are enumerated; the engine
    /// replaces them via [`WinInputInjector::set_monitors`] on every
    /// `LocalDisplays` change.
    pub fn new(data_dir: PathBuf) -> Self {
        let mut this = Self::new_with(data_dir, send_all);
        this.release_on_drop = true;
        this
    }

    /// [`WinInputInjector::new`] with the `SendInput` call injected —
    /// tests drive it headless.
    pub(crate) fn new_with<F>(data_dir: PathBuf, mut send: F) -> Self
    where
        F: FnMut(&[Out]) -> Result<(), InputError>,
    {
        let journal = HeldKeyJournal::new(&data_dir);
        Self::sweep(&journal, &mut send, is_down);
        let mut this = Self {
            monitors: Vec::new(),
            desktop: sm_virtual_desktop(),
            release_on_drop: false,
            held_keys: BTreeSet::new(),
            held_buttons: BTreeSet::new(),
            journal,
            cursor_pos: Box::new(real_cursor_pos),
            eaten_moves: 0,
            eaten_anchor: None,
        };
        this.refresh();
        this
    }

    /// I10: releases what the journal of an earlier run says is held.
    /// Individual send failures are ignored — a secure desktop at startup
    /// just means nothing is injected yet anyway. A button only if it is
    /// down according to `is_down`: a second release could open a menu.
    pub(crate) fn sweep<F>(
        journal: &HeldKeyJournal,
        mut send: F,
        is_down: impl Fn(MouseButton) -> bool,
    ) where
        F: FnMut(&[Out]) -> Result<(), InputError>,
    {
        let held = journal.take();
        for key in held.keys {
            if let Some(out) = key_out(key.scan_code, key.vk, key.extended, false) {
                let _ = send(&[out]);
            }
        }
        for button in held.buttons {
            if is_down(button) {
                let _ = send(&[button_out(button, false)]);
            }
        }
    }

    /// Test seam: swaps the cursor-position read-back.
    #[cfg(test)]
    pub(crate) fn set_cursor_pos(&mut self, read: Box<dyn FnMut() -> (i32, i32) + Send>) {
        self.cursor_pos = read;
    }

    /// Replaces the monitor cache from the engine's latest
    /// `LocalDisplays` enumeration: `rects` are `rcMonitor` bounds as
    /// `Displays::enumerate` reports them (right/bottom exclusive).
    pub fn set_monitors(&mut self, rects: &[PxRect]) {
        self.update(
            rects
                .iter()
                .map(|r| Bounds {
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                })
                .collect(),
        );
    }

    /// Re-enumerates monitor bounds itself (`EnumDisplayMonitors` +
    /// `GetMonitorInfoW` `rcMonitor`).
    pub fn refresh(&mut self) {
        let mut rects: Vec<Bounds> = Vec::new();
        // SAFETY: `enum_monitor_proc` matches `MONITORENUMPROC` and
        // `lparam` points to `rects` on this stack frame for the
        // synchronous duration of the call.
        let _ = unsafe {
            EnumDisplayMonitors(
                None,
                None,
                Some(enum_monitor_proc),
                LPARAM(&raw mut rects as isize),
            )
        };
        self.update(rects);
    }

    /// Stores a fresh monitor set: degenerate rects are dropped and the
    /// normalisation bound is their union — identical to the
    /// `SM_*VIRTUALSCREEN` rect by definition (win32k's virtual screen
    /// is the bounding box of all monitors), differing only for a beat
    /// during an attach/detach transition until the engine's next
    /// `LocalDisplays` report calls `set_monitors`. The metrics serve
    /// as the fallback when nothing usable remains.
    fn update(&mut self, rects: Vec<Bounds>) {
        self.monitors = rects
            .into_iter()
            .filter(|b| b.width() > 0 && b.height() > 0)
            .collect();
        self.desktop = union_bounds(&self.monitors).unwrap_or_else(sm_virtual_desktop);
    }

    /// [`InputInjector::inject`] with the `SendInput` call injected —
    /// the held-set bookkeeping and journal sync are exercised headless.
    pub(crate) fn inject_with<F>(
        &mut self,
        event: &InputEvent,
        mut send: F,
    ) -> Result<(), InputError>
    where
        F: FnMut(&[Out]) -> Result<(), InputError>,
    {
        let outs = plan_event(event, &self.monitors, self.desktop);
        if outs.is_empty() {
            return Ok(());
        }
        // Events carrying an absolute position can be verified: read
        // the cursor before and after the send and check it reached
        // the clamped target.
        let target = match *event {
            InputEvent::MouseMove { x, y } | InputEvent::MouseButton { x, y, .. } => {
                Some(clamp_point(x, y, &self.monitors, self.desktop))
            }
            _ => None,
        };
        let before = target.map(|_| (self.cursor_pos)());
        if let (Some((x, y)), Some((bx, by))) = (target, before)
            && STATE.is_lent()
        {
            // The own hand may move the mouse in this very moment.
            STATE.note_jump(PxPoint { x: bx, y: by }, PxPoint { x, y }, state::now_ms());
        }
        // A send or verdict failure keeps any frozen run going: the
        // next misses then trip `Blocked` sooner — fail toward the
        // fault path on purpose.
        send(&outs)?;
        if let (Some((tx, ty)), Some((bx, by))) = (target, before) {
            self.verify_move(tx, ty, bx, by)?;
        }
        // After verify so an eaten button-down is never journaled held.
        self.note(event);
        Ok(())
    }

    /// The `SendInput` count is not the whole story: the OS drops
    /// injected input aimed at an elevated window without reporting it
    /// (§1.5 — Task Manager focused, UAC, secure desktop). The give-
    /// away is a cursor that never moved: the read-back matches the
    /// pre-send position, not the target. `EATEN_MOVE_LIMIT` frozen
    /// sends in a row mean the input channel is dead weight — report
    /// [`InputError::Blocked`] so the session ends with a `Fault`
    /// instead of looking alive while nothing works. A cursor that
    /// moved *anywhere else* is a person using the real mouse — the
    /// floor handles that contention, this is not a block.
    fn verify_move(&mut self, tx: i32, ty: i32, bx: i32, by: i32) -> Result<(), InputError> {
        let (rx, ry) = (self.cursor_pos)();
        let near = |ax: i32, ay: i32, px: i32, py: i32| {
            (ax - px).abs() <= MOVE_VERIFY_PX && (ay - py).abs() <= MOVE_VERIFY_PX
        };
        if near(rx, ry, tx, ty) {
            // Landed.
            self.eaten_moves = 0;
            self.eaten_anchor = None;
        } else if near(rx, ry, bx, by) {
            // This send did not move the cursor. It counts only when
            // the cursor froze at the SAME spot as the previous miss:
            // a `before` that moved since the last event means the
            // cursor trails the injected stream by a move — alive,
            // just behind — which a fast motion burst otherwise
            // mimics.
            match self.eaten_anchor {
                Some((ax, ay)) if near(bx, by, ax, ay) => self.eaten_moves += 1,
                _ => {
                    self.eaten_anchor = Some((bx, by));
                    self.eaten_moves = 1;
                }
            }
            if self.eaten_moves >= EATEN_MOVE_LIMIT {
                self.eaten_moves = 0;
                self.eaten_anchor = None;
                return Err(InputError::Blocked);
            }
        } else {
            // Moved somewhere else entirely — a person on the real
            // mouse, not a block.
            self.eaten_moves = 0;
            self.eaten_anchor = None;
        }
        Ok(())
    }

    /// [`InputInjector::release_all`] with the `SendInput` call injected.
    pub(crate) fn release_all_with<F>(&mut self, mut send: F)
    where
        F: FnMut(&[Out]) -> Result<(), InputError>,
    {
        // I3: replay one up per held key/button; individual failures are
        // ignored — this path must never fail.
        for key in std::mem::take(&mut self.held_keys) {
            if let Some(out) = key_out(key.scan_code, key.vk, key.extended, false) {
                let _ = send(&[out]);
            }
        }
        for button in std::mem::take(&mut self.held_buttons) {
            note_release();
            let _ = send(&[button_out(button, false)]);
        }
        self.journal.sync(&self.held());
        self.eaten_moves = 0;
        self.eaten_anchor = None;
    }

    /// Updates the held sets after a successful send — a failed
    /// `inject` never reaches this, so `held()` reports what the OS
    /// actually received (I10 journal on every set change).
    fn note(&mut self, event: &InputEvent) {
        match *event {
            InputEvent::Key {
                scan_code,
                vk,
                extended,
                down,
            } => {
                let key = HeldKey {
                    scan_code,
                    vk,
                    extended,
                };
                let changed = if down {
                    self.held_keys.insert(key)
                } else {
                    self.held_keys.remove(&key)
                };
                if changed {
                    self.journal.sync(&self.held());
                }
            }
            InputEvent::MouseButton { button, down, .. } => {
                let changed = if down {
                    self.held_buttons.insert(button)
                } else {
                    note_release();
                    self.held_buttons.remove(&button)
                };
                if changed {
                    self.journal.sync(&self.held());
                }
            }
            InputEvent::MouseMove { .. }
            | InputEvent::MouseDelta { .. }
            | InputEvent::Wheel { .. } => {}
        }
    }
}

impl InputInjector for WinInputInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<(), InputError> {
        self.inject_with(event, send_all)
    }

    fn release_all(&mut self) {
        self.release_all_with(send_all);
    }

    fn held(&self) -> HeldState {
        HeldState {
            keys: self.held_keys.clone(),
            buttons: self.held_buttons.clone(),
        }
    }

    fn redo(&mut self, event: &InputEvent) -> Result<(), InputError> {
        send_all(&plan_event(event, &self.monitors, self.desktop))
    }

    fn press_for_hand(&mut self, button: MouseButton) -> Result<(), InputError> {
        // Without a place, as the hand goes on moving: Windows may mix up what comes
        // at the same moment, and a place would then count as a movement.
        send_all(&[button_out(button, true)])
    }

    fn adopt(&mut self, button: MouseButton) {
        self.held_buttons.insert(button);
        self.journal.sync(&self.held());
    }
}

impl Drop for WinInputInjector {
    /// I3 backstop: an injector dropped without a release must not
    /// strand held keys or buttons. `release_all` cannot fail.
    fn drop(&mut self) {
        if self.release_on_drop {
            self.release_all();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

    /// Distinguishes test directories created by one test process.
    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A fresh directory under the system temp dir, removed on drop.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("yoink-test-{}-{n}-{label}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// `win32k` converts a normalised coordinate `n` (`0..=65535`) back
    /// to pixel `origin + ((n * size) >> 16)` — the round-trip the
    /// normalisation formula must satisfy.
    fn win32k_pixel(n: i32, origin: i32, size: i32) -> i32 {
        origin + (((n as i64 * size as i64) >> 16) as i32)
    }

    #[test]
    fn norm_roundtrips_every_pixel_common_and_odd_sizes() {
        for &(origin, size) in &[
            (0, 1),
            (0, 2),
            (0, 1080),
            (0, 1081),
            (0, 1440),
            (0, 1600),
            (0, 1920),
            (0, 2560),
            // A 3840-wide two-monitor desk, and the same desk shifted
            // left of the primary — negative virtual-desktop coordinates.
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
    fn norm_far_edge_rightmost_column_and_bottom_row() {
        // The legacy `* 65535 / size` formula lost the far edge
        // (deferred (c)): the rightmost column and the bottom row of a
        // 3840x1080 desk must come back exactly.
        let n = norm(3839, 0, 3840);
        assert_eq!(win32k_pixel(n, 0, 3840), 3839, "n={n}");
        let n = norm(1079, 0, 1080);
        assert_eq!(win32k_pixel(n, 0, 1080), 1079, "n={n}");
        // Same far edge relative to a negative origin.
        let n = norm(1919, -1920, 3840);
        assert_eq!(win32k_pixel(n, -1920, 3840), 1919, "n={n}");
    }

    #[test]
    fn point_clamped_to_containing_monitor_before_norm() {
        // L-shaped desk: primary 1920x1080 at the origin, a second
        // 1920x1080 raised 540 px to its right — dead space above the
        // primary and below the secondary.
        let a = Bounds {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let b = Bounds {
            left: 1920,
            top: -540,
            right: 3840,
            bottom: 540,
        };
        let monitors = [a, b];
        let desktop = union_bounds(&monitors).unwrap();
        assert_eq!(
            desktop,
            Bounds {
                left: 0,
                top: -540,
                right: 3840,
                bottom: 1080
            }
        );

        // Points inside a monitor pass through untouched.
        assert_eq!(clamp_point(960, 500, &monitors, desktop), (960, 500));
        assert_eq!(clamp_point(2000, -100, &monitors, desktop), (2000, -100));
        // Dead space: (960,-300) sits above A and left of B — nearer A.
        assert_eq!(clamp_point(960, -300, &monitors, desktop), (960, 0));
        // (1900,-300) is 20 px left of B's column — nearer B than A's
        // top edge — so it clamps to B's left edge.
        assert_eq!(clamp_point(1900, -300, &monitors, desktop), (1920, -300));
        // Below both: 960 is inside A's x-span — nearest is A's bottom.
        assert_eq!(clamp_point(960, 2000, &monitors, desktop), (960, 1079));
        // Off the far top-right: B's top-right pixel.
        assert_eq!(clamp_point(5000, -800, &monitors, desktop), (3839, -540));
        // No monitors at all: the desktop union is the only bound.
        let desk_only = Bounds {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        };
        assert_eq!(clamp_point(500, 500, &[], desk_only), (99, 99));

        // The planned move normalises the CLAMPED pixel against the
        // whole desktop and win32k maps it back to that pixel.
        let Out::Mouse { dx, dy, flags, .. } = move_out(960, -300, &monitors, desktop) else {
            panic!("expected mouse out");
        };
        assert_eq!(dx, norm(960, 0, 3840));
        assert_eq!(dy, norm(0, -540, 1620));
        assert_eq!(win32k_pixel(dx, 0, 3840), 960);
        assert_eq!(win32k_pixel(dy, -540, 1620), 0);
        assert!(flags.contains(MOUSEEVENTF_MOVE));
        assert!(flags.contains(MOUSEEVENTF_ABSOLUTE));
        assert!(flags.contains(MOUSEEVENTF_VIRTUALDESK));
    }

    #[test]
    fn send_input_zero_maps_to_blocked() {
        // A `SendInput` return of 0 is the secure-desktop/UIPI refusal —
        // whatever `GetLastError` says.
        assert_eq!(send_result(0, 2, 5), Err(InputError::Blocked));
        assert_eq!(send_result(0, 1, 0), Err(InputError::Blocked));
        // A full insert is `Ok` regardless of the leftover error code.
        assert_eq!(send_result(2, 2, 5), Ok(()));
        // A partial insert surfaces the OS error, not `Blocked`.
        assert_eq!(send_result(1, 2, 87), Err(InputError::Os(87)));
    }

    /// The scripted `GetCursorPos`: the test's `send` closures move it
    /// (or not) to simulate the OS applying — or eating — an injection.
    struct FakeCursor(std::sync::Arc<(AtomicI32, AtomicI32)>);

    impl FakeCursor {
        fn new(x: i32, y: i32) -> Self {
            Self(std::sync::Arc::new((AtomicI32::new(x), AtomicI32::new(y))))
        }
        fn reader(&self) -> Box<dyn FnMut() -> (i32, i32) + Send> {
            let pos = self.0.clone();
            Box::new(move || (pos.0.load(Ordering::Relaxed), pos.1.load(Ordering::Relaxed)))
        }
        fn set(&self, x: i32, y: i32) {
            self.0.0.store(x, Ordering::Relaxed);
            self.0.1.store(y, Ordering::Relaxed);
        }
    }

    /// A one-monitor injector at (100,100) with the scripted read-back.
    fn verified_injector(dir: &TestDir) -> (WinInputInjector, FakeCursor) {
        let mut injector = WinInputInjector::new_with(dir.path().to_path_buf(), |_| Ok(()));
        injector.set_monitors(&[PxRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }]);
        let cursor = FakeCursor::new(100, 100);
        injector.set_cursor_pos(cursor.reader());
        (injector, cursor)
    }

    /// `SendInput` "succeeds" while UIPI eats the events: the cursor
    /// never moves despite absolute moves asking it to. Enough frozen
    /// sends and the injector reports `Blocked` (§1.5, §1.7).
    #[test]
    fn eaten_moves_report_blocked() {
        let dir = TestDir::new("eaten");
        let (mut injector, _cursor) = verified_injector(&dir);
        let mv = InputEvent::MouseMove { x: 500, y: 500 };
        for i in 0..EATEN_MOVE_LIMIT - 1 {
            assert!(injector.inject_with(&mv, |_| Ok(())).is_ok(), "miss {i}");
        }
        assert_eq!(
            injector.inject_with(&mv, |_| Ok(())),
            Err(InputError::Blocked)
        );
        // The verdict resets the run: the next send starts a fresh count.
        assert!(injector.inject_with(&mv, |_| Ok(())).is_ok());
    }

    /// A cursor that lands on the asked position is a healthy channel:
    /// no misses accrue no matter how many moves go out.
    #[test]
    fn landed_moves_never_count() {
        let dir = TestDir::new("landed");
        let (mut injector, cursor) = verified_injector(&dir);
        let mv = InputEvent::MouseMove { x: 500, y: 500 };
        for _ in 0..EATEN_MOVE_LIMIT + 4 {
            assert!(
                injector
                    .inject_with(&mv, |_| {
                        cursor.set(500, 500);
                        Ok(())
                    })
                    .is_ok()
            );
        }
    }

    /// A cursor that moved somewhere unexpected is a person at the
    /// real mouse fighting the injection — floor contention, not a
    /// block: misses must not accrue.
    #[test]
    fn moved_elsewhere_never_counts() {
        let dir = TestDir::new("fought");
        let (mut injector, cursor) = verified_injector(&dir);
        let mv = InputEvent::MouseMove { x: 500, y: 500 };
        for i in 0..EATEN_MOVE_LIMIT + 4 {
            let nx = 700 + (i as i32) * 10;
            assert!(
                injector
                    .inject_with(&mv, |_| {
                        cursor.set(nx, 300);
                        Ok(())
                    })
                    .is_ok()
            );
        }
    }

    /// A cursor trailing the injected stream by one move: every send's
    /// after-read sits at the previous target, yet the position moved
    /// between sends — lag from a fast motion burst, not an eaten
    /// channel. The frozen run must never accrue.
    #[test]
    fn lagging_cursor_never_counts() {
        let dir = TestDir::new("lagging");
        let (mut injector, cursor) = verified_injector(&dir);
        let mut prev = (100, 100);
        for i in 0..EATEN_MOVE_LIMIT * 3 {
            let mv = InputEvent::MouseMove {
                x: 200 + i as i32 * 30,
                y: 400,
            };
            let behind = prev;
            prev = (mv_pos(&mv), 400);
            assert!(
                injector
                    .inject_with(&mv, |_| {
                        // The OS is a move behind: it applies the
                        // previous send's target now.
                        cursor.set(behind.0, behind.1);
                        Ok(())
                    })
                    .is_ok()
            );
        }
    }

    fn mv_pos(ev: &InputEvent) -> i32 {
        match *ev {
            InputEvent::MouseMove { x, .. } => x,
            _ => unreachable!(),
        }
    }

    /// `release_all` is the leg boundary: a half-finished miss run
    /// must not leak into the next session and trip it early.
    #[test]
    fn release_all_resets_the_miss_run() {
        let dir = TestDir::new("release");
        let (mut injector, _cursor) = verified_injector(&dir);
        let mv = InputEvent::MouseMove { x: 500, y: 500 };
        for _ in 0..EATEN_MOVE_LIMIT - 1 {
            assert!(injector.inject_with(&mv, |_| Ok(())).is_ok());
        }
        injector.release_all_with(|_| Ok(()));
        // Without the reset this run would trip at its first miss.
        for _ in 0..EATEN_MOVE_LIMIT - 1 {
            assert!(injector.inject_with(&mv, |_| Ok(())).is_ok());
        }
        assert_eq!(
            injector.inject_with(&mv, |_| Ok(())),
            Err(InputError::Blocked)
        );
    }

    /// What a visitor clicks with the left button is a left click, also on
    /// the PC of somebody who has the two swapped.
    #[test]
    fn swapped_buttons_are_swapped_back() {
        use MouseButton::{Left, Middle, Right, X1, X2};
        let all = [Left, Right, Middle, X1, X2];
        assert_eq!(all.map(|button| on_the_mouse(button, false)), all);
        let swapped = all.map(|button| on_the_mouse(button, true));
        assert_eq!(swapped, [Right, Left, Middle, X1, X2]);
    }

    #[test]
    fn held_set_tracks_downs_and_release_all_emits_ups() {
        let dir = TestDir::new("held");
        let journal_file = dir.path().join("state").join("held-keys");
        let mut injector = WinInputInjector::new_with(dir.path().to_path_buf(), |_| Ok(()));
        let sent = std::cell::RefCell::new(Vec::<Out>::new());
        let mut record = |outs: &[Out]| {
            sent.borrow_mut().extend_from_slice(outs);
            Ok(())
        };

        let a_down = InputEvent::Key {
            scan_code: 0x1e,
            vk: 0x41,
            extended: false,
            down: true,
        };
        let rctrl_down = InputEvent::Key {
            scan_code: 0x1d,
            vk: 0xa3,
            extended: true,
            down: true,
        };
        injector.inject_with(&a_down, &mut record).unwrap();
        injector.inject_with(&rctrl_down, &mut record).unwrap();
        injector
            .inject_with(
                &InputEvent::MouseButton {
                    button: MouseButton::X1,
                    down: true,
                    x: 10,
                    y: 20,
                },
                &mut record,
            )
            .unwrap();
        // Motions and wheel change nothing.
        injector
            .inject_with(&InputEvent::MouseMove { x: 5, y: 5 }, &mut record)
            .unwrap();
        let held = injector.held();
        assert_eq!(held.keys.len(), 2);
        assert!(held.keys.contains(&HeldKey {
            scan_code: 0x1e,
            vk: 0x41,
            extended: false
        }));
        assert!(held.keys.contains(&HeldKey {
            scan_code: 0x1d,
            vk: 0xa3,
            extended: true
        }));
        assert!(held.buttons.contains(&MouseButton::X1));
        // The journal mirrored the held keys (I10).
        assert!(journal_file.exists());

        // A matching up clears the hold without `release_all`.
        injector
            .inject_with(
                &InputEvent::Key {
                    scan_code: 0x1e,
                    vk: 0x41,
                    extended: false,
                    down: false,
                },
                &mut record,
            )
            .unwrap();
        assert_eq!(injector.held().keys.len(), 1);
        // An unmatched up removes nothing.
        injector
            .inject_with(
                &InputEvent::Key {
                    scan_code: 0x30,
                    vk: 0x42,
                    extended: false,
                    down: false,
                },
                &mut record,
            )
            .unwrap();
        assert_eq!(injector.held().keys.len(), 1);

        // release_all replays one up per held key and button — then the
        // sets and the journal are empty.
        sent.borrow_mut().clear();
        injector.release_all_with(&mut record);
        assert!(injector.held().keys.is_empty());
        assert!(injector.held().buttons.is_empty());
        assert!(!journal_file.exists());
        assert_eq!(sent.borrow().len(), 2);
        // The held right-ctrl replays as scancode+extended key-up.
        assert!(sent.borrow().iter().any(|o| matches!(
            o,
            Out::Key { vk: 0, scan: 0x1d, flags } if flags
                .contains(KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP)
        )));
        // The held X1 replays as an XUP carrying XBUTTON1.
        assert!(sent.borrow().iter().any(|o| matches!(
            o,
            Out::Mouse {
                data: 1,
                flags,
                ..
            } if *flags == MOUSEEVENTF_XUP
        )));

        // A second release_all emits nothing.
        sent.borrow_mut().clear();
        injector.release_all_with(&mut record);
        assert!(sent.borrow().is_empty());
    }

    #[test]
    fn vk_fallback_table_covers_pause_and_media() {
        assert!(vk_needs_fallback(0x13)); // VK_PAUSE
        for vk in [0xa6..=0xac, 0xad..=0xaf, 0xb0..=0xb3, 0xb4..=0xb7]
            .into_iter()
            .flatten()
        {
            assert!(vk_needs_fallback(vk), "vk {vk:#04x}");
        }
        for vk in [0x00, 0x10, 0x11, 0x12, 0x41, 0xa5] {
            assert!(!vk_needs_fallback(vk), "vk {vk:#04x}");
        }

        // Pause: injected via vk even though it carries a scan code —
        // `KEYEVENTF_SCANCODE` cannot express the E1 sequence.
        assert_eq!(
            key_out(0x45, 0x13, true, true),
            Some(Out::Key {
                vk: 0x13,
                scan: 0,
                flags: KEYBD_EVENT_FLAGS(0)
            })
        );
        // A vk-only media key goes the same path, key-up included.
        assert_eq!(
            key_out(0, 0xb3, false, false),
            Some(Out::Key {
                vk: 0xb3,
                scan: 0,
                flags: KEYEVENTF_KEYUP
            })
        );
        // An ordinary key stays on the scancode path: ext and key-up
        // flags compose.
        assert_eq!(
            key_out(0x1d, 0xa3, true, false),
            Some(Out::Key {
                vk: 0,
                scan: 0x1d,
                flags: KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
            })
        );
        assert_eq!(
            key_out(0x1e, 0x41, false, true),
            Some(Out::Key {
                vk: 0,
                scan: 0x1e,
                flags: KEYEVENTF_SCANCODE
            })
        );
        // Neither scan code nor vk: nothing to inject.
        assert_eq!(key_out(0, 0, false, true), None);
    }

    #[test]
    fn x1_x2_buttons_roundtrip_as_xbutton() {
        // X1/X2 go out as MOUSEEVENTF_X* carrying their XBUTTON ids —
        // the same ids the capture hook reads back off `mouseData`.
        for (button, data) in [(MouseButton::X1, 1), (MouseButton::X2, 2)] {
            assert_eq!(
                button_out(button, true),
                Out::Mouse {
                    dx: 0,
                    dy: 0,
                    data,
                    flags: MOUSEEVENTF_XDOWN
                }
            );
            assert_eq!(
                button_out(button, false),
                Out::Mouse {
                    dx: 0,
                    dy: 0,
                    data,
                    flags: MOUSEEVENTF_XUP
                }
            );
        }
        // Primary buttons carry no XBUTTON id.
        for (button, down_flag, up_flag) in [
            (MouseButton::Left, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            (
                MouseButton::Right,
                MOUSEEVENTF_RIGHTDOWN,
                MOUSEEVENTF_RIGHTUP,
            ),
            (
                MouseButton::Middle,
                MOUSEEVENTF_MIDDLEDOWN,
                MOUSEEVENTF_MIDDLEUP,
            ),
        ] {
            assert_eq!(
                button_out(button, true),
                Out::Mouse {
                    dx: 0,
                    dy: 0,
                    data: 0,
                    flags: down_flag
                }
            );
            assert_eq!(
                button_out(button, false),
                Out::Mouse {
                    dx: 0,
                    dy: 0,
                    data: 0,
                    flags: up_flag
                }
            );
        }
        // A button event plans [move to (x,y), button] so the click
        // lands at the captured position (spec §3.6).
        let monitors = [Bounds {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }];
        let desktop = union_bounds(&monitors).unwrap();
        let outs = plan_event(
            &InputEvent::MouseButton {
                button: MouseButton::X2,
                down: true,
                x: 100,
                y: 50,
            },
            &monitors,
            desktop,
        );
        assert_eq!(outs.len(), 2);
        assert_eq!(outs[1], button_out(MouseButton::X2, true));
        let Out::Mouse { dx, dy, flags, .. } = outs[0] else {
            panic!("expected the leading move");
        };
        assert!(flags.contains(MOUSEEVENTF_ABSOLUTE));
        assert_eq!(win32k_pixel(dx, 0, 1920), 100);
        assert_eq!(win32k_pixel(dy, 0, 1080), 50);
    }
}
