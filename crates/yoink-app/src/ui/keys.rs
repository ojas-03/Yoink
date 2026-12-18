//! Keyboard actions and the app-wide key map.
//!
//! Key contexts (set with `.key_context(..)` on an element; a binding with a
//! context only fires while the focused element is inside that context):
//!
//! | Context                | Set by                  | Extra bindings                         |
//! |------------------------|-------------------------|----------------------------------------|
//! | (none, global)         | -                       | Tab, Shift+Tab, Enter, Escape          |
//! | [`PRESSABLE_CONTEXT`]  | `Button`, `Toggle`      | Space = [`Activate`]                   |
//! | [`TEXT_INPUT_CONTEXT`] | `TextInput`             | editing keys (arrows, Home, Ctrl+V...) |
//! | [`MODAL_CONTEXT`]      | `Modal`                 | none; handles Tab, Enter, Escape       |
//! | [`TOPOLOGY_CONTEXT`]   | topology scene          | `NoAction`s shadow Tab/Sh-Tab/Esc      |
//!
//! Dispatch runs from the focused element up to the window root, and the
//! first element with a handler for the action consumes it. So Enter on a
//! focused button presses that button, Enter in a text input submits that
//! input, and Enter anywhere else in a modal confirms the modal.
//!
//! GPUI has no built-in Tab handling: the root view must attach
//! [`with_focus_traversal`] (the `Modal` overrides it to keep Tab inside).
//! Space is only bound inside [`PRESSABLE_CONTEXT`] so typing a space in a
//! text input still inserts a space.

use gpui::{App, InteractiveElement, KeyBinding, NoAction, Window, actions};

/// Key context of buttons and toggles.
pub const PRESSABLE_CONTEXT: &str = "YoinkPressable";
/// Key context of a text input.
pub const TEXT_INPUT_CONTEXT: &str = "YoinkTextInput";
/// Key context of a modal dialog.
pub const MODAL_CONTEXT: &str = "YoinkModal";
/// Key context of the topology scene. Inside it `NoAction` bindings
/// shadow the global Tab / Shift+Tab / Escape so the keystrokes reach
/// the scene's `on_key_down` for the editor's own uses (cycle the
/// selection, deselect — spec "Editor behaviour"). The focused scene is
/// the deepest dispatch node, so these bindings tie the global ones on
/// depth and win on registration order (they are listed last below).
pub const TOPOLOGY_CONTEXT: &str = "YoinkTopology";

actions!(
    yoink,
    [
        /// Move keyboard focus to the next tab stop (Tab).
        FocusNext,
        /// Move keyboard focus to the previous tab stop (Shift+Tab).
        FocusPrev,
        /// Confirm: press the focused button, submit the focused input or
        /// accept the open modal (Enter).
        Confirm,
        /// Cancel: close the open modal (Escape).
        Cancel,
        /// Press the focused button or flip the focused toggle (Space).
        Activate,
    ]
);

actions!(
    yoink_text_input,
    [
        /// Delete the selection or the character before the caret.
        Backspace,
        /// Delete the selection or the character after the caret.
        Delete,
        /// Move the caret one character left.
        Left,
        /// Move the caret one character right.
        Right,
        /// Extend the selection one character left.
        SelectLeft,
        /// Extend the selection one character right.
        SelectRight,
        /// Move the caret to the start.
        Home,
        /// Move the caret to the end.
        End,
        /// Extend the selection to the start.
        SelectHome,
        /// Extend the selection to the end.
        SelectEnd,
        /// Select all text.
        SelectAll,
        /// Paste plain text from the clipboard.
        Paste,
        /// Copy the selection to the clipboard.
        Copy,
        /// Cut the selection to the clipboard.
        Cut,
    ]
);

/// Every binding the app registers, in one list so tests can inspect it.
pub fn key_bindings() -> Vec<KeyBinding> {
    let text = Some(TEXT_INPUT_CONTEXT);
    let topo = Some(TOPOLOGY_CONTEXT);
    vec![
        KeyBinding::new("tab", FocusNext, None),
        KeyBinding::new("shift-tab", FocusPrev, None),
        KeyBinding::new("enter", Confirm, None),
        KeyBinding::new("escape", Cancel, None),
        KeyBinding::new("space", Activate, Some(PRESSABLE_CONTEXT)),
        KeyBinding::new("backspace", Backspace, text),
        KeyBinding::new("delete", Delete, text),
        KeyBinding::new("left", Left, text),
        KeyBinding::new("right", Right, text),
        KeyBinding::new("shift-left", SelectLeft, text),
        KeyBinding::new("shift-right", SelectRight, text),
        KeyBinding::new("home", Home, text),
        KeyBinding::new("end", End, text),
        KeyBinding::new("shift-home", SelectHome, text),
        KeyBinding::new("shift-end", SelectEnd, text),
        KeyBinding::new("ctrl-a", SelectAll, text),
        KeyBinding::new("ctrl-v", Paste, text),
        KeyBinding::new("shift-insert", Paste, text),
        KeyBinding::new("ctrl-c", Copy, text),
        KeyBinding::new("ctrl-insert", Copy, text),
        KeyBinding::new("ctrl-x", Cut, text),
        // Shadow the globals inside the topology scene; see
        // [`TOPOLOGY_CONTEXT`]. These must come last: same-depth ties
        // go to the later binding.
        KeyBinding::new("tab", NoAction, topo),
        KeyBinding::new("shift-tab", NoAction, topo),
        KeyBinding::new("escape", NoAction, topo),
    ]
}

/// Registers [`key_bindings`] with the app. Call once at startup.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys(key_bindings());
}

/// Attaches Tab / Shift+Tab focus traversal over the whole window. Put it
/// on the root element of the root view (which must track a focus handle
/// so the root is on the dispatch path before anything else is focused).
pub fn with_focus_traversal<E: InteractiveElement>(element: E) -> E {
    element
        .on_action(|_: &FocusNext, window: &mut Window, cx: &mut App| window.focus_next(cx))
        .on_action(|_: &FocusPrev, window: &mut Window, cx: &mut App| window.focus_prev(cx))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns `(keystroke, action name, context)` for every binding.
    fn table() -> Vec<(String, &'static str, Option<String>)> {
        key_bindings()
            .iter()
            .map(|binding| {
                let keys = binding
                    .keystrokes()
                    .iter()
                    .map(|k| {
                        let m = &k.inner().modifiers;
                        let mut s = String::new();
                        if m.control {
                            s.push_str("ctrl-");
                        }
                        if m.shift {
                            s.push_str("shift-");
                        }
                        s.push_str(&k.inner().key);
                        s
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                let context = binding.predicate().map(|p| p.to_string());
                (keys, binding.action().name(), context)
            })
            .collect()
    }

    fn find(keys: &str) -> Vec<(&'static str, Option<String>)> {
        table()
            .into_iter()
            .filter(|(k, _, _)| k == keys)
            .map(|(_, action, context)| (action, context))
            .collect()
    }

    #[test]
    fn bindings_cover_tab_shift_tab_enter_escape() {
        let topo = Some(TOPOLOGY_CONTEXT.to_owned());
        assert_eq!(
            find("tab"),
            [("yoink::FocusNext", None), ("zed::NoAction", topo.clone())]
        );
        assert_eq!(
            find("shift-tab"),
            [("yoink::FocusPrev", None), ("zed::NoAction", topo.clone())]
        );
        assert_eq!(find("enter"), [("yoink::Confirm", None)]);
        assert_eq!(
            find("escape"),
            [("yoink::Cancel", None), ("zed::NoAction", topo)]
        );
        // Space must stay scoped: a global binding would swallow spaces
        // typed into text inputs.
        assert_eq!(
            find("space"),
            [("yoink::Activate", Some(PRESSABLE_CONTEXT.to_owned()))]
        );
        // Every editing binding is scoped to the text input.
        for (keys, action, context) in table() {
            if action.starts_with("yoink_text_input::") {
                assert_eq!(
                    context.as_deref(),
                    Some(TEXT_INPUT_CONTEXT),
                    "{keys} -> {action} must be scoped to the text input"
                );
            }
        }
        assert_eq!(
            find("ctrl-v"),
            [(
                "yoink_text_input::Paste",
                Some(TEXT_INPUT_CONTEXT.to_owned())
            )]
        );
    }
}
