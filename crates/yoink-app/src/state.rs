//! Window-free UI bookkeeping for the root view: which page is open, the
//! join attempt the pairing-code prompt belongs to, the quit sequence and
//! a few small formatting helpers. Plain Rust so it is unit-tested without
//! a window; the views only read it and the root view drives it.
//!
//! None of this is business logic: every decision about rooms is the
//! engine's. These types only remember what the user did in this window
//! (the last room they tried to join, whether they asked to quit).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gpui::{Bounds, Keystroke, Pixels};
use yoink_core::{Hotkey, Notice, RoomState, RoomTarget};
use yoink_ui_model::{ActiveModal, HotkeyField, PeerId, hotkey_text, prompts_for_pairing_code};

/// How long quitting waits for the engine to leave the room (members then
/// see "room closed" at once) before quitting anyway.
pub const QUIT_LEAVE_TIMEOUT: Duration = Duration::from_secs(3);

/// The page the main window shows. The user chooses it at the top.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    /// The PCs: how to connect them, and where they stand.
    #[default]
    Pcs,
    /// The settings.
    Settings,
}

impl Page {
    /// All of them, in the order they have at the top.
    pub const ALL: [Self; 2] = [Self::Pcs, Self::Settings];
}

/// What says for a moment that it is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Done {
    /// The pairing code is on the clipboard.
    CodeCopied,
    /// The address new PCs connect to is on the clipboard.
    AddressCopied,
    /// The name of this PC is saved.
    NameSaved,
    /// A hotkey is saved.
    HotkeySaved(HotkeyField),
}

/// Remembers the room the user last tried to join from this window, so a
/// "pairing code needed" notice can open the code prompt for that room.
///
/// - [`CodePrompt::started_join`]: the user pressed a Join button.
/// - [`CodePrompt::on_notice`]: the engine asked for a code (shows the
///   prompt) or said the code was wrong / pairing is locked (shows it
///   again with the error).
/// - [`CodePrompt::submitted`]: the user sent a code; the prompt hides
///   while the host decides (the Joining screen shows instead).
/// - [`CodePrompt::cancel`] / [`CodePrompt::on_room_state`]: forget it.
#[derive(Clone, Debug, Default)]
pub struct CodePrompt {
    /// The room and the label the user saw for it.
    last_join: Option<(RoomTarget, String)>,
    /// The prompt is on screen.
    asking: bool,
}

impl CodePrompt {
    /// The user started joining `target`, shown to them as `label`.
    pub fn started_join(&mut self, target: RoomTarget, label: String) {
        self.last_join = Some((target, label));
        self.asking = false;
    }

    /// Handles a notice from the engine. Returns `true` if it opened (or
    /// re-opened) the prompt.
    pub fn on_notice(&mut self, notice: &Notice) -> bool {
        if self.last_join.is_some() && prompts_for_pairing_code(notice) {
            self.asking = true;
            true
        } else {
            false
        }
    }

    /// The user sent a code: hide the prompt until the engine answers.
    pub fn submitted(&mut self) {
        self.asking = false;
    }

    /// The user cancelled: forget the join attempt.
    pub fn cancel(&mut self) {
        *self = Self::default();
    }

    /// Follows the room state. Once in a room the attempt is over; returns
    /// `true` if one was being tracked, so the caller can dismiss the
    /// pairing notices it left behind.
    pub fn on_room_state(&mut self, room: RoomState) -> bool {
        match room {
            RoomState::Hosting | RoomState::Joined | RoomState::Reconnecting => {
                let had_attempt = self.last_join.is_some();
                self.cancel();
                had_attempt
            }
            RoomState::Idle | RoomState::Joining => false,
        }
    }

    /// The room and label to pass to
    /// [`yoink_ui_model::active_modal_from_snapshot`]; `Some` only while
    /// the prompt should be on screen.
    pub fn visible_target(&self) -> Option<(&RoomTarget, &str)> {
        if !self.asking {
            return None;
        }
        self.last_join
            .as_ref()
            .map(|(target, label)| (target, label.as_str()))
    }
}

/// Why Yoink has ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ended {
    /// The user has quit it.
    #[default]
    Quit,
    /// A new version is to take its place.
    ForUpdate,
}

/// What to do after the user asked to quit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitStep {
    /// Not in a room: quit now.
    QuitNow,
    /// Send `LeaveRoom`, then wait for an idle snapshot (at most
    /// [`QUIT_LEAVE_TIMEOUT`]).
    LeaveThenWait,
    /// Files are being copied: ask first.
    AskFirst,
    /// A quit is already under way; do nothing.
    AlreadyQuitting,
}

/// The quit sequence: leave the room cleanly, then quit (see the
/// `CoreHandle` docs: dropping the engine mid-room only drops the
/// connections, so members would wait 30 s before giving up).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QuitFlow {
    /// The user is asked whether to quit in the middle of a copy.
    asking: bool,
    /// Waiting for the engine to leave the room.
    leaving: bool,
    /// The app has been told to quit.
    done: bool,
}

impl QuitFlow {
    /// The user asked to quit while the room is in `room`. If files are
    /// being copied, they are asked once more.
    pub fn request(&mut self, room: RoomState, copying: bool) -> QuitStep {
        if self.leaving || self.done {
            return QuitStep::AlreadyQuitting;
        }
        self.asking = copying;
        if copying {
            QuitStep::AskFirst
        } else if room == RoomState::Idle {
            self.done = true;
            QuitStep::QuitNow
        } else {
            self.leaving = true;
            QuitStep::LeaveThenWait
        }
    }

    /// The question is open.
    pub fn is_asking(&self) -> bool {
        self.asking
    }

    /// The user would rather not quit.
    pub fn stay(&mut self) {
        self.asking = false;
    }

    /// A new snapshot is in `room`. Returns `true` when it is time to quit.
    pub fn on_room_state(&mut self, room: RoomState) -> bool {
        if self.leaving && room == RoomState::Idle {
            self.leaving = false;
            self.done = true;
            true
        } else {
            false
        }
    }

    /// [`QUIT_LEAVE_TIMEOUT`] passed. Returns `true` when it is time to
    /// quit (the engine never reached idle).
    pub fn on_timeout(&mut self) -> bool {
        if self.leaving {
            self.leaving = false;
            self.done = true;
            true
        } else {
            false
        }
    }

    /// A quit is under way.
    pub fn is_quitting(&self) -> bool {
        self.leaving || self.done
    }
}

/// Which dialog is open, for moving keyboard focus into a dialog when it
/// appears (and out when it goes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModalKey {
    /// The pairing-code prompt; `true` while pairing is locked (the code
    /// field is hidden, so focus goes to the dialog itself).
    Code(bool),
    /// A join request, by the asking device's fingerprint prefix and
    /// name (see [`ModalKey::approve`]).
    Approve(String),
    /// The identity reset prompt.
    Reset,
    /// Whether to quit in the middle of a copy.
    Quit,
    /// The list of windows to show on another PC.
    PickWindow,
}

impl ModalKey {
    /// The key of a join request from `device_name` (`fp_prefix`).
    /// `yoink-app` cannot name `DeviceId` (no `yoink-proto` dependency),
    /// so the visible identity stands in for it.
    pub fn approve(fp_prefix: &str, device_name: &str) -> Self {
        Self::Approve(format!("{fp_prefix} {device_name}"))
    }

    /// The key of `modal`; `locked` is whether the code prompt is locked.
    pub fn of(modal: &ActiveModal, locked: bool) -> Self {
        match modal {
            ActiveModal::EnterPairingCode { .. } => Self::Code(locked),
            ActiveModal::ApproveJoinRequest {
                fp_prefix,
                device_name,
                ..
            } => Self::approve(fp_prefix, device_name),
            ActiveModal::ConfirmCorruptIdentityReset { .. } => Self::Reset,
            ActiveModal::ConfirmQuit => Self::Quit,
            ActiveModal::PickWindow { .. } => Self::PickWindow,
        }
    }
}

/// Files are held over the window with the mouse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// They go to this PC if they are let go now.
    For(PeerId),
    /// It has to be said first to which one.
    Undecided,
}

/// Where the PCs that take files stand on the page: whatever is drawn there reports it.
pub type DropSpots = Rc<RefCell<Vec<(PeerId, Bounds<Pixels>)>>>;

/// A dialog that the user has opened on the page of the PCs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialog {
    /// How to connect one more.
    AddPc,
    /// Where the cursor crosses between this one of the row and the next.
    Crossing(usize),
}

/// What the tray menu reflects, so the root view tells the tray only
/// about changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayMenu {
    /// "Resume sharing" instead of "Pause sharing".
    pub paused: bool,
    /// "Leave room" is enabled: this PC is in a room, joining included
    /// (leaving then cancels the join, like the room screen's Cancel).
    pub leave_enabled: bool,
    /// The PCs a window can be shown on, by the names on the workspace page.
    pub others: Vec<String>,
}

impl TrayMenu {
    /// The menu for this room state, sharing pause and other PCs.
    pub fn new(room: RoomState, paused: bool, others: Vec<String>) -> Self {
        Self {
            paused,
            leave_enabled: room != RoomState::Idle,
            others,
        }
    }
}

/// The positions of every pairing notice in `notices`, highest first, so
/// sending `DismissNotice` for each in order removes exactly those (the
/// engine handles commands in order and lower indices do not move).
pub fn pairing_notice_indices_desc(notices: &[Notice]) -> Vec<usize> {
    notices
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, notice)| prompts_for_pairing_code(notice))
        .map(|(index, _)| index)
        .collect()
}

/// Whole seconds left of a `total_secs` pairing lockout after `elapsed`.
pub fn lockout_remaining(total_secs: u32, elapsed: Duration) -> u32 {
    let elapsed = u32::try_from(elapsed.as_secs()).unwrap_or(u32::MAX);
    total_secs.saturating_sub(elapsed)
}

/// The countdown shown while pairing is locked.
pub fn lockout_text(remaining: u32) -> String {
    let unit = if remaining == 1 { "second" } else { "seconds" };
    format!("Too many wrong codes. You can try again in {remaining} {unit}.")
}

/// The keys that somebody presses in a field for a shortcut, as they are written there.
/// `None` for whatever only edits the field: one letter, also as a capital, or with Ctrl
/// alone.
pub fn pressed_keys(stroke: &Keystroke) -> Option<String> {
    let held = &stroke.modifiers;
    let edits = !(held.alt || held.platform || held.control && held.shift);
    let names = [
        (held.control, "ctrl"),
        (held.alt, "alt"),
        (held.shift, "shift"),
        (held.platform, "win"),
    ];
    let names = names.into_iter().filter(|(held, _)| *held);
    let keys = names.map(|(_, name)| name).chain([stroke.key.as_str()]);
    let hotkey = Hotkey::parse(&keys.collect::<Vec<_>>().join("+"))?;
    // A function key does not edit anything.
    let is_function = (0x70..=0x87).contains(&hotkey.vk);
    let is_meant = !edits || held.control && is_function;
    (is_meant && hotkey.is_usable()).then(|| hotkey_text(hotkey))
}

/// The suggested name for a new room.
pub fn default_room_name(device_name: &str) -> String {
    format!("{device_name}'s room")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    use super::*;

    fn address() -> RoomTarget {
        address_on(yoink_core::DEFAULT_PORT)
    }

    fn address_on(port: u16) -> RoomTarget {
        RoomTarget::Address(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
    }

    #[test]
    fn code_prompt_opens_only_for_a_join_started_here() {
        let mut prompt = CodePrompt::default();
        assert!(!prompt.on_notice(&Notice::AuthenticationRequired));
        assert_eq!(prompt.visible_target(), None);

        prompt.started_join(address(), "127.0.0.1:47800".to_owned());
        assert_eq!(prompt.visible_target(), None);
        assert!(!prompt.on_notice(&Notice::JoinDenied));
        assert_eq!(prompt.visible_target(), None);
        assert!(prompt.on_notice(&Notice::AuthenticationRequired));
        assert_eq!(
            prompt.visible_target(),
            Some((&address(), "127.0.0.1:47800"))
        );
    }

    #[test]
    fn code_prompt_hides_after_submit_and_reopens_on_wrong_code() {
        let mut prompt = CodePrompt::default();
        prompt.started_join(address(), "host".to_owned());
        prompt.on_notice(&Notice::AuthenticationRequired);
        prompt.submitted();
        assert_eq!(prompt.visible_target(), None);
        assert!(!prompt.on_room_state(RoomState::Joining));
        assert!(prompt.on_notice(&Notice::PairingFailed));
        assert!(prompt.visible_target().is_some());
        prompt.submitted();
        assert!(prompt.on_notice(&Notice::PairingLockedOut { seconds: 30 }));
        assert!(prompt.visible_target().is_some());
    }

    #[test]
    fn code_prompt_is_forgotten_on_cancel_and_once_in_a_room() {
        let mut prompt = CodePrompt::default();
        prompt.started_join(address(), "host".to_owned());
        prompt.on_notice(&Notice::AuthenticationRequired);
        prompt.cancel();
        assert_eq!(prompt.visible_target(), None);
        assert!(!prompt.on_notice(&Notice::PairingFailed));

        prompt.started_join(address_on(1), "Office".to_owned());
        prompt.on_notice(&Notice::AuthenticationRequired);
        prompt.submitted();
        assert!(!prompt.on_room_state(RoomState::Idle));
        assert!(prompt.on_room_state(RoomState::Joined));
        assert!(!prompt.on_notice(&Notice::PairingFailed));
        assert!(!prompt.on_room_state(RoomState::Joined));
    }

    #[test]
    fn a_new_join_replaces_the_remembered_room() {
        let mut prompt = CodePrompt::default();
        prompt.started_join(address(), "first".to_owned());
        prompt.on_notice(&Notice::AuthenticationRequired);
        prompt.started_join(address_on(2), "second".to_owned());
        assert_eq!(prompt.visible_target(), None);
        prompt.on_notice(&Notice::AuthenticationRequired);
        assert_eq!(prompt.visible_target(), Some((&address_on(2), "second")));
    }

    #[test]
    fn quitting_while_idle_quits_at_once() {
        let mut quit = QuitFlow::default();
        assert!(!quit.is_quitting());
        assert_eq!(quit.request(RoomState::Idle, false), QuitStep::QuitNow);
        assert!(quit.is_quitting());
        let again = quit.request(RoomState::Idle, false);
        assert_eq!(again, QuitStep::AlreadyQuitting);
        assert!(!quit.on_room_state(RoomState::Idle));
        assert!(!quit.on_timeout());
    }

    #[test]
    fn quitting_in_a_room_waits_for_idle_once() {
        let mut quit = QuitFlow::default();
        assert!(!quit.on_room_state(RoomState::Idle));
        let step = quit.request(RoomState::Hosting, false);
        assert_eq!(step, QuitStep::LeaveThenWait);
        // Its copies end with the room.
        let again = quit.request(RoomState::Hosting, true);
        assert_eq!(again, QuitStep::AlreadyQuitting);
        assert!(!quit.is_asking());
        assert!(!quit.on_room_state(RoomState::Hosting));
        assert!(quit.on_room_state(RoomState::Idle));
        assert!(!quit.on_room_state(RoomState::Idle));
        assert!(!quit.on_timeout());
        assert!(quit.is_quitting());
    }

    #[test]
    fn quitting_in_the_middle_of_a_copy_asks_first() {
        let mut quit = QuitFlow::default();
        for _ in 0..2 {
            let step = quit.request(RoomState::Joined, true);
            assert_eq!(step, QuitStep::AskFirst);
            assert!(quit.is_asking() && !quit.is_quitting());
        }
        quit.stay();
        assert!(!quit.is_asking() && !quit.is_quitting());
        quit.request(RoomState::Joined, true);
        // "Quit now", or the copy is done.
        let step = quit.request(RoomState::Joined, false);
        assert_eq!(step, QuitStep::LeaveThenWait);
        assert!(!quit.is_asking() && quit.is_quitting());
    }

    #[test]
    fn quitting_gives_up_waiting_after_the_timeout() {
        let mut quit = QuitFlow::default();
        let step = quit.request(RoomState::Joined, false);
        assert_eq!(step, QuitStep::LeaveThenWait);
        assert!(quit.on_timeout());
        assert!(!quit.on_room_state(RoomState::Idle));
        assert!(!quit.on_timeout());
    }

    #[test]
    fn pairing_notices_are_listed_highest_index_first() {
        let notices = [
            Notice::AuthenticationRequired,
            Notice::RoomFull,
            Notice::PairingFailed,
            Notice::JoinDenied,
            Notice::PairingLockedOut { seconds: 5 },
        ];
        assert_eq!(pairing_notice_indices_desc(&notices), [4, 2, 0]);
        assert!(pairing_notice_indices_desc(&[Notice::RoomFull]).is_empty());
    }

    #[test]
    fn lockout_counts_down_whole_seconds_to_zero() {
        assert_eq!(lockout_remaining(30, Duration::ZERO), 30);
        assert_eq!(lockout_remaining(30, Duration::from_millis(1_500)), 29);
        assert_eq!(lockout_remaining(30, Duration::from_secs(30)), 0);
        assert_eq!(lockout_remaining(30, Duration::from_secs(u64::MAX)), 0);
        assert_eq!(
            lockout_text(1),
            "Too many wrong codes. You can try again in 1 second."
        );
        assert_eq!(
            lockout_text(12),
            "Too many wrong codes. You can try again in 12 seconds."
        );
    }

    #[test]
    fn modal_keys_tell_dialogs_apart() {
        let code = ActiveModal::EnterPairingCode {
            target_label: "x".to_owned(),
            target: address(),
            lockout_secs: None,
            error: None,
        };
        assert_eq!(ModalKey::of(&code, false), ModalKey::Code(false));
        assert_ne!(ModalKey::of(&code, true), ModalKey::of(&code, false));
        assert_eq!(
            ModalKey::approve("aaaaaaaa", "PC"),
            ModalKey::Approve("aaaaaaaa PC".to_owned())
        );
        assert_ne!(
            ModalKey::approve("aaaaaaaa", "PC"),
            ModalKey::approve("bbbbbbbb", "PC")
        );
        let reset = ActiveModal::ConfirmCorruptIdentityReset {
            explanation: String::new(),
        };
        assert_eq!(ModalKey::of(&reset, false), ModalKey::Reset);
    }

    #[test]
    fn tray_leave_room_enabled_only_in_room() {
        for (room, enabled) in [
            (RoomState::Idle, false),
            (RoomState::Joining, true),
            (RoomState::Hosting, true),
            (RoomState::Joined, true),
            (RoomState::Reconnecting, true),
        ] {
            let menu = TrayMenu::new(room, false, Vec::new());
            assert_eq!(menu.leave_enabled, enabled, "{room:?}");
            assert!(!menu.paused);
        }
        assert!(TrayMenu::new(RoomState::Idle, true, Vec::new()).paused);
        assert_ne!(
            TrayMenu::new(RoomState::Idle, false, Vec::new()),
            TrayMenu::new(RoomState::Joined, false, Vec::new())
        );
        // Another PC changes the menu.
        assert_ne!(
            TrayMenu::new(RoomState::Joined, false, vec!["Laptop".to_owned()]),
            TrayMenu::new(RoomState::Joined, false, Vec::new())
        );
    }

    /// A shortcut is pressed rather than typed; what edits the field still does that.
    #[test]
    fn keys_that_are_pressed_are_written_down() {
        let pressed = |keys: &'static str| pressed_keys(&Keystroke::parse(keys).unwrap());
        for (keys, text) in [
            ("ctrl-alt-l", "Ctrl+Alt+L"),
            ("ctrl-alt-shift-h", "Ctrl+Alt+Shift+H"),
            ("ctrl-f5", "Ctrl+F5"),
            ("alt-space", "Alt+Space"),
            ("ctrl-shift-pageup", "Ctrl+Shift+Pageup"),
        ] {
            assert_eq!(pressed(keys).as_deref(), Some(text));
        }
        for keys in [
            "a",
            "shift-a",
            "ctrl-a",
            "ctrl-v",
            "left",
            "backspace",
            "f5",
            "enter",
        ] {
            assert_eq!(pressed(keys), None, "{keys}");
        }
        // Until a key is there that is more than a modifier, nothing is written.
        let mut only_held = Keystroke::parse("ctrl-alt-l").unwrap();
        only_held.key = "alt".to_owned();
        assert_eq!(pressed_keys(&only_held), None);
    }

    #[test]
    fn default_room_name_uses_the_device_name() {
        assert_eq!(default_room_name("Desk PC"), "Desk PC's room");
    }
}
