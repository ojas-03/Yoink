//! Input capture, injection, cursor presentation and session traits
//! (spec 3.4, phase-3 plan §1.4–§1.6 and §1.14–§1.15). The Win32
//! implementations live in `yoink-platform-windows`; the fakes in
//! `yoink-testkit`.
//!
//! Invariant I6 applies to every type here: `Debug` output never prints
//! keycodes, because a scan code or virtual-key number is keystroke
//! content. [`Hotkey`] is the exception — it is a configured setting,
//! printed by name the way `config.toml` stores it.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use yoink_layout::PxPoint;

/// Why an input call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    /// An OS call failed; carries its raw error code.
    #[error("os error {0}")]
    Os(u32),
    /// Injection was refused: a secure desktop (lock screen, UAC) or
    /// UIPI is in the way (phase-3 §1.5 `Fault` path).
    #[error("input injection was blocked")]
    Blocked,
    /// The platform cannot perform this operation at all.
    #[error("input operation unsupported on this platform")]
    Unsupported,
}

/// A mouse button, matching the Win32 button set. On the wire
/// (phase-3 §1.1) it travels as `button: u8`; invalid codes are a
/// decode-time drop, not a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MouseButton {
    /// The left (primary) button.
    Left,
    /// The right (secondary) button.
    Right,
    /// The middle (wheel) button.
    Middle,
    /// The first extra button (XBUTTON1, usually "back").
    X1,
    /// The second extra button (XBUTTON2, usually "forward").
    X2,
}

/// One captured or injectable input event (spec §3.4 plus the phase-3
/// extensions `MouseDelta` and `vk` on `Key`, §1.1/§1.4). `Copy` and
/// fixed-size so the input thread can push it onto a pre-allocated ring
/// without allocating (I4).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// Absolute cursor position in physical pixels, virtual-desktop
    /// coordinates (may be negative).
    MouseMove {
        /// Horizontal coordinate.
        x: i32,
        /// Vertical coordinate.
        y: i32,
    },
    /// Relative mouse motion from the raw-input sink. Only this covers
    /// motion the clamped hook position cannot express — the cursor
    /// pinned at a screen edge while the user keeps pushing (§1.4).
    MouseDelta {
        /// Horizontal movement in pixels.
        dx: i32,
        /// Vertical movement in pixels.
        dy: i32,
    },
    /// A mouse button transition at a cursor position (spec §3.6).
    MouseButton {
        /// Which button.
        button: MouseButton,
        /// `true` for down, `false` for up.
        down: bool,
        /// Cursor x at the transition.
        x: i32,
        /// Cursor y at the transition.
        y: i32,
    },
    /// Wheel rotation in raw units: 120 per notch, fractional notches
    /// possible on high-resolution wheels (spec §3.4).
    Wheel {
        /// Horizontal wheel units.
        dx: i32,
        /// Vertical wheel units.
        dy: i32,
    },
    /// A key transition. `scan_code == 0` is legal only when `vk != 0`:
    /// scancode injection is primary and `vk` the fallback for keys
    /// scancodes cannot express (Pause, media) — §1.1.
    Key {
        /// The scan code.
        scan_code: u16,
        /// The virtual-key code.
        vk: u16,
        /// The extended-key flag (right-side modifiers, arrows, ...).
        extended: bool,
        /// `true` for down, `false` for up.
        down: bool,
    },
}

/// Stands in for a keycode in `Debug` output (I6).
struct Redacted;

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl fmt::Debug for InputEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::MouseMove { x, y } => f
                .debug_struct("MouseMove")
                .field("x", &x)
                .field("y", &y)
                .finish(),
            Self::MouseDelta { dx, dy } => f
                .debug_struct("MouseDelta")
                .field("dx", &dx)
                .field("dy", &dy)
                .finish(),
            Self::MouseButton { button, down, x, y } => f
                .debug_struct("MouseButton")
                .field("button", &button)
                .field("down", &down)
                .field("x", &x)
                .field("y", &y)
                .finish(),
            Self::Wheel { dx, dy } => f
                .debug_struct("Wheel")
                .field("dx", &dx)
                .field("dy", &dy)
                .finish(),
            Self::Key { extended, down, .. } => f
                .debug_struct("Key")
                .field("scan_code", &Redacted)
                .field("vk", &Redacted)
                .field("extended", &extended)
                .field("down", &down)
                .finish(),
        }
    }
}

/// Whether captured input still reaches local applications (spec §3.4,
/// phase-3 §1.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    /// Events are reported and still delivered locally. The mode while
    /// `Local` (the edge trigger needs the motion) and while an `Enter`
    /// is in flight — swallowing starts only on `Granted`.
    Observe,
    /// Events are reported and NOT delivered locally. The mode while
    /// `Remote`.
    Swallow,
}

/// What the capture thread reports (phase-3 §1.4): input events and the
/// control events that ride the same ring, so nothing needs polling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureEvent {
    /// A captured input event.
    Input(InputEvent),
    /// The same, but no program has got it, as the mouse is lent
    /// ([`InputCapture::lend`]). A movement comes as a
    /// [`InputEvent::MouseDelta`], and where a button was pressed says nothing.
    Kept(InputEvent),
    /// The panic hotkey matched (I2). The hook already restored local
    /// input; this tells the engine to tear the session down.
    PanicHotkey,
    /// The lock-cursor hotkey toggled. Locking the cursor is an engine
    /// decision — crossings are suppressed while locked (§1.10).
    LockCursorToggled,
    /// The send-window hotkey matched: the window in front goes to the other
    /// PC, or back.
    SendWindow,
    /// The engine heartbeat went stale, or a non-droppable event could
    /// not be queued: capture failed open and stopped swallowing (I1).
    WatchdogTripped,
    /// A hook was found dead and reinstalled (§1.3 liveness probes).
    HookReinstalled,
}

/// The queue the input thread pushes events into: a cloneable,
/// try-send-only `async_channel::Sender` (phase-3 §1.4). Hook callbacks
/// never block (I4); a `forward_capture` task drains it into the
/// engine's `NetEvent` queue, coalescing motion latest-wins.
pub type CaptureSink = async_channel::Sender<CaptureEvent>;

/// A key the injector currently holds down, identified the same way an
/// injected [`InputEvent::Key`] is — `scan_code == 0` marks a vk-only
/// key, so `vk` is part of the identity.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct HeldKey {
    /// The scan code (0 for vk-only keys).
    pub scan_code: u16,
    /// The virtual-key code (0 when only a scancode was injected).
    pub vk: u16,
    /// The extended-key flag.
    pub extended: bool,
}

impl fmt::Debug for HeldKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // I6: keycodes never appear in Debug output.
        f.write_str("HeldKey(<redacted>)")
    }
}

/// Everything an injector still holds down: the set
/// [`InputInjector::release_all`] must release (I3). The control machine
/// mirrors it to restore a consistent local state on handover (§1.11).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldState {
    /// Held keys.
    pub keys: BTreeSet<HeldKey>,
    /// Held mouse buttons.
    pub buttons: BTreeSet<MouseButton>,
}

/// A key combination of modifiers plus exactly one non-modifier key:
/// the panic hotkey (I2) and the lock-cursor hotkey. The text form —
/// `ctrl+alt+shift+h` — is what [`Hotkey::parse`] reads, `Display`
/// writes and `config.toml` persists. `vk` is a Win32 virtual-key code;
/// it is a *configured* key, not captured input, so `Debug` prints the
/// same text form.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hotkey {
    /// Ctrl must be held.
    pub ctrl: bool,
    /// Alt must be held.
    pub alt: bool,
    /// Shift must be held.
    pub shift: bool,
    /// The Windows key must be held.
    pub win: bool,
    /// The virtual-key code of the non-modifier key.
    pub vk: u16,
}

/// The named (non-alphanumeric) keys [`Hotkey::parse`] accepts and
/// `Display` prints, with their Win32 virtual-key codes.
const NAMED_KEYS: &[(&str, u16)] = &[
    ("backspace", 0x08),
    ("tab", 0x09),
    ("enter", 0x0D),
    ("pause", 0x13),
    ("capslock", 0x14),
    ("escape", 0x1B),
    ("space", 0x20),
    ("pageup", 0x21),
    ("pagedown", 0x22),
    ("end", 0x23),
    ("home", 0x24),
    ("left", 0x25),
    ("up", 0x26),
    ("right", 0x27),
    ("down", 0x28),
    ("printscreen", 0x2C),
    ("insert", 0x2D),
    ("delete", 0x2E),
    ("numlock", 0x90),
    ("scrolllock", 0x91),
];

/// Aliases [`Hotkey::parse`] accepts beside the canonical names; the
/// canonical name is what `Display` writes back.
const KEY_ALIASES: &[(&str, u16)] = &[
    ("return", 0x0D),
    ("esc", 0x1B),
    ("pgup", 0x21),
    ("pgdn", 0x22),
    ("prtsc", 0x2C),
    ("ins", 0x2D),
    ("del", 0x2E),
];

/// The virtual-key code a single key token names, or `None`.
fn key_token_vk(token: &str) -> Option<u16> {
    if token.len() == 1 {
        let c = token.as_bytes()[0];
        return match c {
            b'a'..=b'z' => Some(0x41 + u16::from(c - b'a')),
            b'0'..=b'9' => Some(0x30 + u16::from(c - b'0')),
            _ => None,
        };
    }
    if let Some(&(_, vk)) = NAMED_KEYS.iter().find(|(name, _)| *name == token) {
        return Some(vk);
    }
    if let Some(&(_, vk)) = KEY_ALIASES.iter().find(|(name, _)| *name == token) {
        return Some(vk);
    }
    // `f1` ..= `f24`: VK_F1 is 0x70.
    if let Some(n) = token
        .strip_prefix('f')
        .and_then(|rest| rest.parse::<u16>().ok())
        .filter(|n| (1..=24).contains(n))
    {
        return Some(0x70 + n - 1);
    }
    // `vk` plus hex, `0x` prefix optional — the `Display` fallback for
    // keys without a name.
    if let Some(rest) = token.strip_prefix("vk") {
        return u16::from_str_radix(rest.strip_prefix("0x").unwrap_or(rest), 16)
            .ok()
            .filter(|vk| *vk != 0);
    }
    None
}

/// The canonical name `Display` uses for `vk`.
fn key_vk_name(vk: u16) -> Option<String> {
    match vk {
        0x41..=0x5a => Some(char::from(b'a' + u8::try_from(vk - 0x41).unwrap_or(0)).to_string()),
        0x30..=0x39 => Some(char::from(b'0' + u8::try_from(vk - 0x30).unwrap_or(0)).to_string()),
        0x70..=0x87 => Some(format!("f{}", vk - 0x70 + 1)),
        _ => NAMED_KEYS
            .iter()
            .find(|(_, v)| *v == vk)
            .map(|(name, _)| (*name).to_string()),
    }
}

impl Hotkey {
    /// The panic hotkey when the user has not chosen one (I2):
    /// Ctrl+Alt+Shift+H.
    pub const DEFAULT_PANIC: Hotkey = Hotkey {
        ctrl: true,
        alt: true,
        shift: true,
        win: false,
        vk: 0x48, // 'h'
    };

    /// The lock-cursor hotkey when the user has not chosen one:
    /// Ctrl+Alt+L.
    pub const DEFAULT_LOCK_CURSOR: Hotkey = Hotkey {
        ctrl: true,
        alt: true,
        shift: false,
        win: false,
        vk: 0x4c, // 'l'
    };

    /// The hotkey that sends a window to the other PC when the user has not
    /// chosen one: Ctrl+Alt+W.
    pub const DEFAULT_SEND_WINDOW: Hotkey = Hotkey {
        ctrl: true,
        alt: true,
        shift: false,
        win: false,
        vk: 0x57, // 'w'
    };

    /// Parses `text` such as `ctrl+alt+shift+h`. Tokens are
    /// case-insensitive `+`-separated parts: the modifier names `ctrl`
    /// (`control`), `alt`, `shift`, `win` (`meta`, `super`), then one key
    /// — a letter or digit, `f1`..`f24`, a [`NAMED_KEYS`] name or alias,
    /// or `vk` plus hexadecimal. Returns `None` when there is no
    /// non-modifier key, more than one, or an unknown token.
    pub fn parse(text: &str) -> Option<Self> {
        let mut hotkey = Hotkey {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            vk: 0,
        };
        let mut have_key = false;
        for token in text.split('+') {
            let part = token.trim().to_ascii_lowercase();
            match part.as_str() {
                "ctrl" | "control" => hotkey.ctrl = true,
                "alt" => hotkey.alt = true,
                "shift" => hotkey.shift = true,
                "win" | "meta" | "super" => hotkey.win = true,
                _ => {
                    if have_key {
                        // A second non-modifier token is malformed.
                        return None;
                    }
                    hotkey.vk = key_token_vk(&part)?;
                    have_key = true;
                }
            }
        }
        have_key.then_some(hotkey)
    }

    /// Whether this chord works as a global hotkey (I2): the key must be
    /// an ordinary key the keyboard hook sees — not a modifier (holding
    /// it changes the held set the match needs exactly, so the chord
    /// either never fires or fires on every press of that modifier) and
    /// not a mouse button — and Ctrl, Alt or Win must be part of it, so
    /// ordinary typing cannot set it off.
    pub fn is_usable(&self) -> bool {
        let modifier_or_mouse = matches!(
            self.vk,
            0x01..=0x06 | 0x10..=0x12 | 0x5b | 0x5c | 0xa0..=0xa5
        );
        !modifier_or_mouse && (self.ctrl || self.alt || self.win)
    }
}

impl fmt::Debug for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for Hotkey {
    /// Writes the canonical `ctrl+alt+shift+h` form [`Hotkey::parse`]
    /// reads back.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for (flag, name) in [
            (self.ctrl, "ctrl"),
            (self.alt, "alt"),
            (self.shift, "shift"),
            (self.win, "win"),
        ] {
            if flag {
                if !first {
                    f.write_str("+")?;
                }
                f.write_str(name)?;
                first = false;
            }
        }
        if !first {
            f.write_str("+")?;
        }
        match key_vk_name(self.vk) {
            Some(name) => f.write_str(&name),
            None => write!(f, "vk0x{:02x}", self.vk),
        }
    }
}

/// A hotkey is a string in both human-readable and binary formats.
impl Serialize for Hotkey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// Serde visitor that reads a hotkey from its text form.
struct HotkeyVisitor;

impl de::Visitor<'_> for HotkeyVisitor {
    type Value = Hotkey;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a hotkey such as \"ctrl+alt+shift+h\"")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        // The error names the expected shape only; it never echoes the
        // input, which may be arbitrarily long (I8 on disk data).
        Hotkey::parse(v).ok_or_else(|| E::custom("expected a hotkey such as \"ctrl+alt+shift+h\""))
    }
}

impl<'de> Deserialize<'de> for Hotkey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(HotkeyVisitor)
    }
}

/// The hotkeys the capture path matches on its own thread (phase-3
/// §1.4): matching must work even while the engine is deadlocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureConfig {
    /// Returns control to the local device at once (I2).
    pub panic_hotkey: Hotkey,
    /// Toggles whether the cursor is pinned to this device.
    pub lock_cursor_hotkey: Hotkey,
    /// Shows the window in front on the other PC, or sends it back.
    pub send_window_hotkey: Hotkey,
}

impl CaptureConfig {
    /// Whether all hotkeys are usable and distinct: the panic hotkey
    /// (I2) must always be reachable, so a set that fails this is never
    /// applied.
    pub fn is_usable(&self) -> bool {
        let all = [
            self.panic_hotkey,
            self.lock_cursor_hotkey,
            self.send_window_hotkey,
        ];
        let distinct = all[0] != all[1] && all[0] != all[2] && all[1] != all[2];
        distinct && all.iter().all(Hotkey::is_usable)
    }

    /// Makes it usable and changes as little as possible. Settings from before
    /// there was a hotkey for windows may use its default for something else:
    /// what the user has chosen stays, and the new one moves.
    pub fn repaired(self) -> Self {
        let others = [true, false].map(|win| Hotkey {
            win,
            shift: !win,
            ..Hotkey::DEFAULT_SEND_WINDOW
        });
        let moved = [Hotkey::DEFAULT_SEND_WINDOW].into_iter().chain(others);
        let moved = moved.map(|send_window_hotkey| Self {
            send_window_hotkey,
            ..self
        });
        let mut all = std::iter::once(self).chain(moved);
        all.find(Self::is_usable).unwrap_or_default()
    }
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            panic_hotkey: Hotkey::DEFAULT_PANIC,
            lock_cursor_hotkey: Hotkey::DEFAULT_LOCK_CURSOR,
            send_window_hotkey: Hotkey::DEFAULT_SEND_WINDOW,
        }
    }
}

/// Observes or swallows local input; detects the panic and lock-cursor
/// hotkeys on the input thread itself (spec §3.4, phase-3 §1.4).
///
/// `Sync` because `set_mode`/`configure` are called from the engine
/// thread while the capture runs on the input thread. Call ordering:
/// [`InputCapture::start`] returns a cloneable [`InputHeartbeat`]
/// handle; the engine spawns the `HEARTBEAT_INTERVAL_MS` task on the
/// handle after `start` and never needs the capture object itself for
/// heartbeats, so [`InputCapture::stop`] keeps its exclusive `&mut`
/// contract.
pub trait InputCapture: Send + Sync {
    /// Installs capture and starts pushing [`CaptureEvent`]s into
    /// `sink`. Returns the liveness handle the engine's heartbeat task
    /// beats on (I1). On `Err`, no hooks are installed and nothing is
    /// queued.
    fn start(&mut self, sink: CaptureSink) -> Result<Arc<dyn InputHeartbeat>, InputError>;

    /// Switches between [`CaptureMode::Observe`] and
    /// [`CaptureMode::Swallow`]. Immediate: the hook callbacks read the
    /// mode on the very next event.
    fn set_mode(&self, mode: CaptureMode);

    /// Writes one engine-liveness beat (I1). The engine's interval task
    /// beats through the [`InputHeartbeat`] handle `start` returns —
    /// this method performs the same write for callers that hold the
    /// capture object itself.
    fn heartbeat(&self);

    /// Replaces the hotkeys the input thread matches. May be called
    /// while capture runs.
    fn configure(&self, config: CaptureConfig);

    /// Removes capture entirely; every hook and helper window is gone
    /// on return (I10). Safe to call after a failed `start`.
    fn stop(&mut self);

    /// Forgets every key the hooks believe is held. Called on lock,
    /// unlock, suspend and resume: keys released on the secure desktop
    /// (the Win of Win+L) never reach the hooks, and a phantom held
    /// modifier would both leak into the next crossing and stop the
    /// panic hotkey, which matches the held set exactly (I2).
    fn forget_held(&self) {}

    /// While `on`, Escape is reported but reaches no program: it ends what
    /// the cursor carries here.
    fn keep_escape(&self, _on: bool) {}

    /// Somebody else gets the mouse and the keyboard of this PC (ADR 0024). What
    /// its own user does meanwhile reaches no program: it comes as
    /// [`CaptureEvent::Kept`], and whoever lends them does it again.
    fn lend(&self);

    /// Ends that, if no more was kept than these events, which have been `done`
    /// again. Movements do not count. `false`: something is still on its way, and
    /// has to be done again before anything reaches a program by itself.
    fn end_lending(&self, done: u64) -> bool;
}

/// The cloneable engine-liveness handle [`InputCapture::start`] returns
/// (phase-3 §1.2, I1): interior mutability over the shared state block
/// the hook callbacks read. The engine's `HEARTBEAT_INTERVAL_MS` task
/// holds one clone; clones may outlive the capture object.
pub trait InputHeartbeat: Send + Sync {
    /// Writes one engine-liveness beat. The hook callbacks only swallow
    /// while a beat is fresher than `WATCHDOG_MS`.
    fn beat(&self);
}

/// Injects mouse and keyboard input as the session's target (spec §3.4,
/// phase-3 §1.5). `Send` but not `Sync`: the engine's input path calls
/// it serially.
pub trait InputInjector: Send {
    /// Injects one event. `Err(InputError::Blocked)` means the OS
    /// refused (secure desktop, elevated UI, UIPI) — the session's
    /// `Fault` path, not a crash.
    fn inject(&mut self, event: &InputEvent) -> Result<(), InputError>;

    /// Replays key-ups and button-ups for everything still held (I3).
    /// MUST NOT fail: it runs on every session end, including panic and
    /// watchdog paths.
    fn release_all(&mut self);

    /// What is currently held down — the tracking behind
    /// [`InputInjector::release_all`].
    fn held(&self) -> HeldState;

    /// Presses a button where the cursor is, for a hand on this PC that holds it
    /// already, though Windows does not know of that. Its release comes from the
    /// hand.
    fn press_for_hand(&mut self, button: MouseButton) -> Result<(), InputError>;

    /// Does again what this PC's own user has done while the mouse was lent. It
    /// does not count as held here: his hand sees to the release.
    fn redo(&mut self, event: &InputEvent) -> Result<(), InputError>;

    /// Another part of Yoink has pressed this button. It is held like any
    /// other from now on, for [`InputInjector::release_all`] too.
    fn adopt(&mut self, button: MouseButton);
}

/// Hides and parks the local cursor and restores it at a point (spec
/// §3.4, phase-3 §1.6): while `Remote`, a topmost layered shim window
/// with a transparent class cursor follows the hardware cursor — it
/// dies with the process, so a crash cannot strand a hidden cursor.
pub trait CursorPresenter: Send {
    /// Hides the local cursor under the shim window (enters `Remote`).
    fn hide(&mut self) -> Result<(), InputError>;

    /// Destroys the shim and moves the cursor to `at` — the session
    /// start point or a mapped re-entry (returns to `Local`).
    fn show_at(&mut self, at: PxPoint) -> Result<(), InputError>;

    /// Parks the cursor out of the way while it stays hidden (the
    /// auxiliary of §1.6).
    fn park(&mut self) -> Result<(), InputError>;

    /// The cursor is about to work in a window that somebody uses from afar (ADR
    /// 0024). It is not seen there. A picture of it stays at `at`, where its own
    /// user has it; `None` if he has it on another PC. Returns whether it is out of
    /// sight already; otherwise it is in a moment, and this can be asked again.
    fn lend(&mut self, at: Option<PxPoint>) -> Result<bool, InputError>;

    /// Its own user has moved it: the picture goes there.
    fn move_picture(&mut self, at: PxPoint);

    /// The cursor is at `at` again, and no picture any more; with `None` it is
    /// hidden and parked, as its user has it on another PC.
    fn take_back(&mut self, at: Option<PxPoint>) -> Result<(), InputError>;
}

/// A session-change or power notification (phase-3 §1.14): every one
/// ends control sessions fail-open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    /// The session was locked (secure desktop).
    Locked,
    /// The session was unlocked.
    Unlocked,
    /// The machine is suspending.
    Suspended,
    /// The machine resumed from suspend.
    Resumed,
    /// The session became remote (RDP connected).
    BecameRemote,
    /// The session became console again (RDP disconnected).
    BecameConsole,
}

/// Lock, unlock, suspend, resume and console/remote session
/// notifications (spec §3.4, phase-3 §1.14).
pub trait SessionEvents: Send {
    /// Whether the process runs in a remote (RDP) session — the
    /// startup `GetSystemMetrics(SM_REMOTESESSION)` check behind
    /// `Snapshot.remote_session`.
    fn remote_session(&self) -> bool;

    /// One receiver for [`SessionEvent`]s. Like the other platform
    /// event channels, clones share one queue rather than broadcast:
    /// use a single consumer.
    fn events(&self) -> async_channel::Receiver<SessionEvent>;

    /// What this PC may not turn off by itself from now on.
    fn stay_on(&self, what: StayOn);
}

/// What a PC may not turn off by itself, though nobody may be touching it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StayOn {
    /// All of it may be turned off.
    #[default]
    Nothing,
    /// It does not go to sleep: files are on their way.
    Awake,
    /// Its screen stays on too: another PC shows a window of it, and Windows
    /// draws nothing while the screen is off.
    WithScreen,
}

/// A monitor in the box around all of its PC's monitors, whose width and
/// height count as 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MapRect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

/// One PC in the [`RoomMap`].
#[derive(Debug, Clone, PartialEq)]
pub struct MapScreen {
    /// The PC; how a test recognises it.
    pub device: yoink_layout::DeviceId,
    /// Width of the box around its monitors divided by its height.
    pub aspect: f32,
    /// Its monitors.
    pub monitors: Vec<MapRect>,
    /// It is this PC.
    pub own: bool,
    /// Our cursor is on it.
    pub has_cursor: bool,
}

/// A PC whose cursor is here, drawn as a dot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MapVisitor {
    /// The PC.
    pub device: yoink_layout::DeviceId,
    /// Its [`guest_color`], 0xRRGGBB.
    pub color: u32,
}

/// The small map at the edge of the screen: who is visiting this PC and,
/// while our own cursor is on another one, where in the room it is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RoomMap {
    /// The PCs whose cursors are here.
    pub visitors: Vec<MapVisitor>,
    /// Everyone's screens from left to right; empty while our cursor is
    /// at home.
    pub screens: Vec<MapScreen>,
    /// Where our cursor is in the box of the screen that has it, `0..=1`
    /// both ways.
    pub cursor: Option<(f32, f32)>,
    /// The colour others see our cursor in, 0xRRGGBB.
    pub color: u32,
}

impl RoomMap {
    /// The same map before the cursor is drawn.
    pub fn without_cursor(&self) -> Self {
        Self {
            cursor: None,
            ..self.clone()
        }
    }
}

/// Where the room map sits while shown: a persisted user
/// preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MapPlacement {
    /// Top centre of the primary monitor.
    #[default]
    TopCentre,
    /// The middle of the primary monitor's left edge.
    LeftMiddle,
}

/// A drawn guest cursor on the target's screen (phase-3b §P3b-C, ADR
/// 0011): a coloured arrow plus the controller's device name at its last
/// motion position in this device's screen pixels. `color` is a 0xRRGGBB
/// value from [`guest_color`] so every surface uses the same assignment.
#[derive(Debug, Clone, PartialEq)]
pub struct GuestSprite {
    /// The guest controller's device.
    pub device: yoink_layout::DeviceId,
    /// Display name drawn under the arrow. Empty for the cursor of this
    /// PC's own user, which needs no arrow and is only tagged with its load.
    pub name: String,
    /// What it carries, drawn beside the name.
    pub load: Option<crate::CursorLoad>,
    /// Arrow colour, 0xRRGGBB.
    pub color: u32,
    /// Last motion position x, screen px.
    pub x: i32,
    /// Last motion position y, screen px.
    pub y: i32,
    /// `true` while this device holds the floor: the real cursor is
    /// already its arrow, so only the name label draws beside it —
    /// every remote cursor on the screen stays identified (alpha
    /// finding: a name appeared only once two cursors shared a screen).
    pub floor: bool,
}

/// The fixed 8-colour palette for guest cursors (ADR 0011), 0xRRGGBB:
/// saturated hues that stay readable over both dark and light desktops.
pub const GUEST_PALETTE: [u32; 8] = [
    0xFF5F57, // red
    0xFEBC2E, // amber
    0x28C840, // green
    0x00C2FF, // cyan
    0x2F7BFF, // blue
    0xAF52DE, // purple
    0xFF6EC7, // pink
    0xFF9F0A, // orange
];

/// The stable palette colour for a device id (ADR 0011): same id, same
/// colour on every target and every run. FNV-1a over the id bytes —
/// cheap, deterministic, no entropy requirement.
pub fn guest_color(device: &yoink_layout::DeviceId) -> u32 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in device.0 {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x00000100000001B3);
    }
    GUEST_PALETTE[(hash % GUEST_PALETTE.len() as u64) as usize]
}

/// The room map and the cursors of visiting PCs: utility windows on their
/// own thread, topmost, click-through, never focused. Purely cosmetic, so
/// none of the calls fail and a window that cannot be created means there
/// is no overlay.
pub trait TopologyOverlay: Send {
    /// Shows this map, or none. Called at motion rate while our cursor is
    /// on another PC.
    fn set_map(&mut self, map: Option<RoomMap>);

    /// Where on screen the map sits; may change while it is shown.
    fn set_placement(&mut self, placement: MapPlacement);

    /// Replaces the whole set of drawn guest cursors (phase-3b §P3b-C):
    /// one per guest session, at its last position in screen pixels.
    /// Called at motion rate. An empty list clears every sprite.
    fn set_guests(&mut self, guests: Vec<GuestSprite>);
}

/// Whether the foreground app occupies the screen exclusively (phase-3
/// §1.10): edge crossings are suppressed while exclusive fullscreen —
/// `SHQueryUserNotificationState` reporting `QUNS_RUNNING_D3D_FULL_SCREEN`
/// or `QUNS_BUSY` on Win32.
pub trait ForegroundState: Send + Sync {
    /// Whether an exclusive-fullscreen or attention-grabbing app is in
    /// the foreground.
    fn exclusive_fullscreen(&self) -> bool;

    /// Whether the mouse gets to Yoink itself at this place: to its window, a menu
    /// or a widget. Windows of other PCs that are shown here are not Yoink.
    fn yoink_has_mouse(&self, at: PxPoint) -> bool;

    /// The same for the keyboard.
    fn yoink_has_keys(&self) -> bool;
}

/// The platform input stack wired into `EngineConfig::input` (phase-3
/// §1.15): the five phase-3 traits plus the
/// phase-3b [`TopologyOverlay`]. `None` means the build never installs
/// hooks and shares no input.
pub struct InputDevices {
    /// Observes or swallows local input (T2).
    pub capture: Box<dyn InputCapture>,
    /// Injects input and releases held keys (T3).
    pub injector: Box<dyn InputInjector>,
    /// Hides, parks and restores the local cursor (T6).
    pub cursor: Box<dyn CursorPresenter>,
    /// The topology mini-map under the badge (phase-3b §P3b-B).
    pub overlay: Box<dyn TopologyOverlay>,
    /// Lock, suspend and remote-session notifications (T8).
    pub session_events: Box<dyn SessionEvents>,
    /// Exclusive-fullscreen detection for the edge trigger (T5).
    pub foreground: Box<dyn ForegroundState>,
    /// The system clipboard (phase-4 P4-T1); `None` shares no
    /// clipboard while everything else still works.
    pub clipboard: Option<Box<dyn crate::clipboard::Clipboard>>,
    /// Files dragged with the mouse (phase 5b); `None` lets the cursor
    /// cross without them.
    pub drags: Option<Box<dyn crate::file_drags::FileDrags>>,
    /// The windows of this PC, to be shown on others (phase 6); `None` shows
    /// none.
    pub windows: Option<std::sync::Arc<dyn crate::windows::WindowCatalog>>,
    /// Shows windows of other PCs here; `None` takes none.
    pub stage: Option<Box<dyn crate::windows::WindowStage>>,
    /// Takes windows that are on another PC off the screen; with `None` they
    /// stay there as well.
    pub away: Option<Box<dyn crate::windows::AwayWindows>>,
}

impl fmt::Debug for InputDevices {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InputDevices").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn input_event_debug_redacts_keycodes() {
        // I6: a scan code or vk is keystroke content — Debug must not
        // print either, on the event itself or wrapped in CaptureEvent.
        let key = InputEvent::Key {
            scan_code: 0x1e,
            vk: 0x41,
            extended: false,
            down: true,
        };
        for text in [
            format!("{key:?}"),
            format!("{:?}", CaptureEvent::Input(key)),
        ] {
            for leaked in ["0x1e", "1e}", "30", "0x41", "41}", "65"] {
                assert!(!text.contains(leaked), "{leaked:?} leaks in {text:?}");
            }
            assert!(text.contains("<redacted>"), "{text:?}");
            // The observable fields still show.
            assert!(text.contains("down: true"), "{text:?}");
            assert!(text.contains("extended: false"), "{text:?}");
        }

        // Non-key variants keep their payloads: positions and button
        // names are not keystroke content.
        let text = format!(
            "{:?}",
            InputEvent::MouseButton {
                button: MouseButton::X2,
                down: true,
                x: 3839,
                y: 0,
            }
        );
        assert!(text.contains("X2") && text.contains("3839"), "{text:?}");
        assert!(format!("{:?}", InputEvent::MouseMove { x: -5, y: 7 }).contains("-5"));
        assert!(format!("{:?}", InputEvent::MouseDelta { dx: 3, dy: -9 }).contains("-9"));
        assert!(format!("{:?}", InputEvent::Wheel { dx: 0, dy: 120 }).contains("120"));

        // Held-key tracking redacts the same way.
        let key = HeldKey {
            scan_code: 0x1e,
            vk: 0x41,
            extended: false,
        };
        let mut held = HeldState::default();
        held.keys.insert(key);
        let text = format!("{held:?}");
        for leaked in ["0x1e", "30", "0x41", "65"] {
            assert!(!text.contains(leaked), "{leaked:?} leaks in {text:?}");
        }
    }

    #[test]
    fn hotkey_usability_rejects_modifier_mouse_and_bare_keys() {
        let usable = |t: &str| Hotkey::parse(t).is_some_and(|h| h.is_usable());
        assert!(Hotkey::DEFAULT_PANIC.is_usable());
        assert!(Hotkey::DEFAULT_LOCK_CURSOR.is_usable());
        assert!(usable("ctrl+shift+f9"));
        assert!(usable("win+f2"));
        // A modifier as the key: never matches, or matches every press.
        for t in [
            "ctrl+vk0xa0",
            "ctrl+vk0xa2",
            "alt+vk0x10",
            "win+vk0x5c",
            "ctrl+vk0x12",
        ] {
            assert!(!usable(t), "{t}");
        }
        // Mouse buttons never reach the keyboard hook.
        assert!(!usable("ctrl+vk0x01"));
        assert!(!usable("ctrl+alt+vk0x06"));
        // No Ctrl/Alt/Win: ordinary typing.
        assert!(!usable("h"));
        assert!(!usable("shift+h"));
        let [p, l, w] = [
            Hotkey::DEFAULT_PANIC,
            Hotkey::DEFAULT_LOCK_CURSOR,
            Hotkey::DEFAULT_SEND_WINDOW,
        ];
        assert!(config(p, l, w).is_usable());
        for (p, l, w) in [(p, p, w), (p, l, p), (p, l, l)] {
            assert!(!config(p, l, w).is_usable());
        }
    }

    fn config(p: Hotkey, l: Hotkey, w: Hotkey) -> CaptureConfig {
        CaptureConfig {
            panic_hotkey: p,
            lock_cursor_hotkey: l,
            send_window_hotkey: w,
        }
    }

    /// A user who has the new default for something else keeps his hotkeys.
    #[test]
    fn a_new_hotkey_gives_way_to_those_of_the_user() {
        let hotkey = |t: &str| Hotkey::parse(t).unwrap();
        let [p, l, w] = [
            Hotkey::DEFAULT_PANIC,
            Hotkey::DEFAULT_LOCK_CURSOR,
            Hotkey::DEFAULT_SEND_WINDOW,
        ];
        assert_eq!(config(p, l, w).repaired(), config(p, l, w));
        let moved = config(w, l, w).repaired();
        assert_eq!((moved.panic_hotkey, moved.lock_cursor_hotkey), (w, l));
        assert!(moved.is_usable());
        let both = config(w, hotkey("ctrl+alt+win+w"), w).repaired();
        assert_eq!(both.lock_cursor_hotkey, hotkey("ctrl+alt+win+w"));
        assert!(both.is_usable());
        // Whatever cannot work at all goes back to the defaults.
        assert_eq!(
            config(hotkey("h"), l, w).repaired(),
            CaptureConfig::default()
        );
        assert_eq!(config(l, l, w).repaired(), CaptureConfig::default());
    }

    #[test]
    fn hotkey_parse_display_roundtrip() {
        let cases = [
            ("ctrl+alt+shift+h", Hotkey::DEFAULT_PANIC),
            ("ctrl+alt+l", Hotkey::DEFAULT_LOCK_CURSOR),
            (
                "f5",
                Hotkey {
                    ctrl: false,
                    alt: false,
                    shift: false,
                    win: false,
                    vk: 0x74,
                },
            ),
            (
                "shift+win+delete",
                Hotkey {
                    ctrl: false,
                    alt: false,
                    shift: true,
                    win: true,
                    vk: 0x2e,
                },
            ),
            (
                "ctrl+alt+shift+win+f24",
                Hotkey {
                    ctrl: true,
                    alt: true,
                    shift: true,
                    win: true,
                    vk: 0x87,
                },
            ),
            (
                "9",
                Hotkey {
                    ctrl: false,
                    alt: false,
                    shift: false,
                    win: false,
                    vk: 0x39,
                },
            ),
        ];
        for (text, hotkey) in cases {
            assert_eq!(Hotkey::parse(text), Some(hotkey), "{text:?}");
            assert_eq!(hotkey.to_string(), text);
            // parse(display(x)) is the identity.
            assert_eq!(Hotkey::parse(&hotkey.to_string()), Some(hotkey));
        }

        // Case-insensitive, whitespace-tolerant, with accepted aliases.
        assert_eq!(
            Hotkey::parse(" CTRL+ALT+SHIFT+H "),
            Some(Hotkey::DEFAULT_PANIC)
        );
        assert_eq!(
            Hotkey::parse("ctrl+alt+delete"),
            Hotkey::parse("ctrl+alt+del")
        );
        assert_eq!(Hotkey::parse("ctrl+return"), Hotkey::parse("ctrl+enter"));
        assert_eq!(Hotkey::parse("meta+escape"), Hotkey::parse("win+esc"));

        // A nameless key survives the round-trip through `vk0x..`.
        let nameless = Hotkey {
            ctrl: true,
            alt: false,
            shift: false,
            win: false,
            vk: 0xe5,
        };
        assert_eq!(nameless.to_string(), "ctrl+vk0xe5");
        assert_eq!(Hotkey::parse("ctrl+vk0xe5"), Some(nameless));

        // Malformed inputs are refused.
        for bad in [
            "",
            "ctrl",
            "ctrl+",
            "+h",
            "ctrl++h",
            "ctrl+alt+shift+h+f1",
            "bogus",
            "ctrl+bogus",
            "f0",
            "f25",
            "vk0x0",
            "ctrl+alt+shift++",
            "h f",
        ] {
            assert_eq!(Hotkey::parse(bad), None, "{bad:?}");
        }

        // The persisted form round-trips through serde too.
        let parsed = Hotkey::parse("ctrl+alt+shift+h").unwrap();
        assert_eq!(parsed.to_string(), "ctrl+alt+shift+h");
        assert_eq!(parsed.vk, 0x48);
        assert_eq!(Hotkey::DEFAULT_LOCK_CURSOR.vk, 0x4c);
        assert_eq!(CaptureConfig::default().panic_hotkey, Hotkey::DEFAULT_PANIC);
    }
}
