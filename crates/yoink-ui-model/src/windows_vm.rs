//! Windows that are shown on another PC, as the user sees them on the room page
//! (phase 6): those that are, and the list to choose one from.

use yoink_core::{Command, ShareDirection, SharedWindowState, Snapshot, WindowId, WindowInfo};
use yoink_proto::{DeviceId, MAX_TITLE_CHARS, sanitize_name};

use crate::rooms_vm::ActiveModal;
use crate::roster_vm::{MemberRow, RoomScreenViewModel, peer_name};

/// A window of one PC that is shown on another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedWindowRow {
    /// Names it in `Command::EndWindow`.
    pub id: u64,
    /// What it calls itself.
    pub title: String,
    /// Where it is shown or from, and how that stands.
    pub detail: String,
    /// What ends it.
    pub button: &'static str,
}

/// All of them, both ways.
pub fn shared_window_rows(s: &Snapshot) -> Vec<SharedWindowRow> {
    let rows = s.windows.iter().map(|w| {
        let peer = peer_name(s, w.peer);
        let ours = w.direction == ShareDirection::Out;
        SharedWindowRow {
            id: w.id,
            title: window_title(&w.title),
            detail: match (w.state, ours) {
                (SharedWindowState::Away, _) => format!("{peer} is out of reach, waiting for it…"),
                (SharedWindowState::Connecting, true) => format!("Opening on {peer}…"),
                (SharedWindowState::Live, true) => format!("Shown on {peer}"),
                (SharedWindowState::Minimized, true) => {
                    format!("Minimised here, so {peer} can't see it")
                }
                (SharedWindowState::Minimized, false) => format!("From {peer}, minimised there"),
                (SharedWindowState::Connecting | SharedWindowState::Live, false) => {
                    format!("From {peer}")
                }
            },
            button: match (ours, s.settings.windows_leave) {
                (true, true) => "Bring back",
                (true, false) => "Stop showing",
                (false, _) => "Send back",
            },
        }
    });
    rows.collect()
}

/// A window of this PC to choose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowChoice {
    /// Names it in `Command::ShowWindow`.
    pub window: WindowId,
    /// What it calls itself.
    pub title: String,
    /// Why it cannot be chosen.
    pub why_not: Option<&'static str>,
}

/// The PCs a window can be shown on, by their names on the room page: for the
/// tray menu.
pub fn window_targets(s: &Snapshot) -> Vec<String> {
    let members = RoomScreenViewModel::from_snapshot(s).members.into_iter();
    let there = members.filter(|m| m.can_show_window);
    there.map(|m| m.display_name).collect()
}

/// The user wants to show a window of this PC on another one, and chooses it
/// from a list.
#[derive(Debug, Clone)]
pub struct WindowPicker {
    on: DeviceId,
    open: Vec<WindowInfo>,
}

impl WindowPicker {
    /// For the PC in this row of the room page, with the windows that are open
    /// now.
    pub fn new(member: &MemberRow, open: Vec<WindowInfo>) -> Self {
        let on = member.device_id;
        Self { on, open }
    }

    /// The list, as long as the other PC can be reached.
    pub fn modal(&self, s: &Snapshot) -> Option<ActiveModal> {
        let mut members = RoomScreenViewModel::from_snapshot(s).members.into_iter();
        let member = members.find(|m| m.device_id == self.on && m.can_show_window)?;
        Some(ActiveModal::PickWindow {
            name: member.display_name,
            note: if s.settings.windows_leave {
                "It moves there, and a small widget stays here. The icon on that brings it back."
            } else {
                "It stays open here, and can be used on both PCs."
            },
            choices: self.choices(s),
        })
    }

    /// Shows the window that was chosen.
    pub fn command(&self, window: WindowId) -> Command {
        let on = self.on;
        Command::ShowWindow { window, on }
    }

    /// In the order they came in, but those that cannot be chosen last.
    fn choices(&self, s: &Snapshot) -> Vec<WindowChoice> {
        let is_there = |id: WindowId| {
            let mut shown = s.windows.iter();
            shown.any(|w| w.peer == self.on && w.window == Some(id))
        };
        let choices = self.open.iter().map(|w| WindowChoice {
            window: w.id,
            title: window_title(&w.title),
            why_not: if is_there(w.id) {
                Some("Already shown there")
            } else if w.minimized {
                Some("Minimised")
            } else {
                None
            },
        });
        let mut choices: Vec<_> = choices.collect();
        choices.sort_by_key(|choice| choice.why_not.is_some());
        choices
    }
}

/// Any program can call its window anything, or nothing.
fn window_title(raw: &str) -> String {
    let title = sanitize_name(raw, MAX_TITLE_CHARS);
    if title.is_empty() {
        "Window without a name".to_owned()
    } else {
        title
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use yoink_core::{RoomState, SharedWindow};

    use super::*;
    use crate::test_support::{device, member, snapshot};

    fn shared(id: u64, direction: ShareDirection, state: SharedWindowState) -> SharedWindow {
        let ours = direction == ShareDirection::Out;
        SharedWindow {
            id,
            peer: device(2),
            direction,
            window: ours.then_some(WindowId(id)),
            title: "Letter".to_owned(),
            state,
        }
    }

    fn with(windows: Vec<SharedWindow>) -> Snapshot {
        let mut s = snapshot();
        s.roster = vec![member(2, "Laptop", false, true)];
        s.windows = windows;
        s
    }

    #[test]
    fn rows_say_where_a_window_is_and_how_that_stands() {
        use ShareDirection::{In, Out};
        use SharedWindowState::{Away, Connecting, Live, Minimized};
        let cases = [
            (Out, Connecting, "Opening on Laptop…"),
            (Out, Live, "Shown on Laptop"),
            (Out, Minimized, "Minimised here, so Laptop can't see it"),
            (Out, Away, "Laptop is out of reach, waiting for it…"),
            (In, Live, "From Laptop"),
            (In, Minimized, "From Laptop, minimised there"),
            (In, Away, "Laptop is out of reach, waiting for it…"),
        ];
        for (n, (direction, state, detail)) in cases.into_iter().enumerate() {
            let mut s = with(vec![shared(n as u64, direction, state)]);
            let rows = shared_window_rows(&s);
            assert_eq!((rows[0].id, rows[0].title.as_str()), (n as u64, "Letter"));
            assert_eq!(rows[0].detail, detail);
            // Of a window that is on both screens only the showing ends.
            s.settings.windows_leave = false;
            let buttons = [rows[0].button, shared_window_rows(&s)[0].button];
            let wanted = if direction == Out {
                ["Bring back", "Stop showing"]
            } else {
                ["Send back"; 2]
            };
            assert_eq!(buttons, wanted);
        }
    }

    #[test]
    fn choices_say_why_a_window_cannot_be_shown() {
        let window = |id: u64, title: &str, minimized: bool| WindowInfo {
            id: WindowId(id),
            title: title.to_owned(),
            minimized,
        };
        let open = [
            window(1, "Letter", false),
            window(2, "Notes", true),
            window(3, "  \u{202E}\n", false),
            window(4, &"long ".repeat(100), false),
        ];
        let mut s = with(vec![shared(
            1,
            ShareDirection::Out,
            SharedWindowState::Live,
        )]);
        s.room = RoomState::Hosting;
        s.roster.push(member(3, "Office PC", false, true));
        let list = |s: &Snapshot, row: usize| {
            let members = RoomScreenViewModel::from_snapshot(s).members;
            let picker = WindowPicker::new(&members[row], open.to_vec());
            let Command::ShowWindow { window, on } = picker.command(WindowId(3)) else {
                panic!("another command");
            };
            assert_eq!((window, on), (WindowId(3), members[row].device_id));
            match picker.modal(s) {
                Some(ActiveModal::PickWindow {
                    name,
                    note,
                    choices,
                }) => {
                    assert!(note.contains("widget"));
                    (name, choices)
                }
                other => panic!("{other:?}"),
            }
        };
        let (name, there) = list(&s, 0);
        assert_eq!(name, "Laptop");
        let ids: Vec<u64> = there.iter().map(|choice| choice.window.0).collect();
        assert_eq!(ids, [3, 4, 1, 2]);
        assert_eq!(there[0].title, "Window without a name");
        assert!(there[1].title.chars().count() <= MAX_TITLE_CHARS);
        let why: Vec<_> = there.iter().map(|choice| choice.why_not).collect();
        let wanted = [None, None, Some("Already shown there"), Some("Minimised")];
        assert_eq!(why, wanted);
        // On another PC it is not shown yet.
        let (name, there) = list(&s, 1);
        assert_eq!((name.as_str(), there[0].window), ("Office PC", WindowId(1)));
        assert_eq!(there[0].why_not, None);
        assert_eq!(window_targets(&s), ["Laptop", "Office PC"]);
        // Nothing to choose for a PC that has gone.
        let members = RoomScreenViewModel::from_snapshot(&s).members;
        let picker = WindowPicker::new(&members[0], open.to_vec());
        s.roster[0].online = false;
        assert_eq!(picker.modal(&s), None);
        assert_eq!(window_targets(&s), ["Office PC"]);
    }
}
