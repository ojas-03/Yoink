//! Hotkey matching on the input thread itself (I2).
//!
//! The panic hotkey must work while the engine is deadlocked — while it
//! is the only way back to local control — so the keyboard callback
//! matches configured chords itself, before the swallow decision, and
//! clears `SWALLOW` in the same callback. The matching is pure: the
//! callback only feeds it a vk, a "down" flag and the held-modifier
//! bitmask it tracks.

use yoink_platform::{CaptureConfig, Hotkey};

/// Bit in a held-modifier mask: any Ctrl (left or right) is down.
pub const HELD_CTRL: u8 = 1;
/// Bit in a held-modifier mask: any Alt.
pub const HELD_ALT: u8 = 1 << 1;
/// Bit in a held-modifier mask: any Shift.
pub const HELD_SHIFT: u8 = 1 << 2;
/// Bit in a held-modifier mask: any Windows key.
pub const HELD_WIN: u8 = 1 << 3;

// Win32 virtual-key codes for the modifier keys (left, right and the
// generic forms SendInput may report).
const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_MENU: u16 = 0x12;
const VK_LWIN: u16 = 0x5B;
const VK_RWIN: u16 = 0x5C;
const VK_LSHIFT: u16 = 0xA0;
const VK_RSHIFT: u16 = 0xA1;
const VK_LCONTROL: u16 = 0xA2;
const VK_RCONTROL: u16 = 0xA3;
const VK_LMENU: u16 = 0xA4;
const VK_RMENU: u16 = 0xA5;

/// The [`SharedState::mod_held`](super::state::SharedState) index for
/// `vk`, or `None` when `vk` is not a modifier key. One slot per vk —
/// set semantics, so auto-repeat key-downs cannot corrupt the held set.
/// Groups: ctrl `0..=2`, alt `3..=5`, shift `6..=8`, win `9..=10`.
pub const MOD_HELD_LEN: usize = 11;

/// The [`SharedState::mod_held`](super::state::SharedState) index for
/// `vk`'s modifier, or `None` when `vk` is not a modifier key.
pub const fn modifier_index(vk: u16) -> Option<usize> {
    match vk {
        VK_CONTROL => Some(0),
        VK_LCONTROL => Some(1),
        VK_RCONTROL => Some(2),
        VK_MENU => Some(3),
        VK_LMENU => Some(4),
        VK_RMENU => Some(5),
        VK_SHIFT => Some(6),
        VK_LSHIFT => Some(7),
        VK_RSHIFT => Some(8),
        VK_LWIN => Some(9),
        VK_RWIN => Some(10),
        _ => None,
    }
}

/// The held-modifier bits `hotkey` demands: its chord is matched only
/// when the held modifiers are *exactly* this set — an extra held
/// modifier (say Win on `ctrl+alt+shift+h`) means no match.
pub const fn required_mask(hotkey: &Hotkey) -> u8 {
    let mut mask = 0u8;
    if hotkey.ctrl {
        mask |= HELD_CTRL;
    }
    if hotkey.alt {
        mask |= HELD_ALT;
    }
    if hotkey.shift {
        mask |= HELD_SHIFT;
    }
    if hotkey.win {
        mask |= HELD_WIN;
    }
    mask
}

/// Whether `vk` pressed while `held` modifiers are down completes
/// `hotkey`'s chord.
pub const fn combo_matches(hotkey: &Hotkey, vk: u16, held: u8) -> bool {
    vk == hotkey.vk && held == required_mask(hotkey)
}

/// Which configured hotkey a key-down completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matched {
    /// The panic hotkey: restore local control at once (I2).
    Panic,
    /// The lock-cursor hotkey: toggle the engine-side cursor lock.
    LockCursor,
    /// The send-window hotkey: the window in front goes to the other PC.
    SendWindow,
}

/// Matches a key-down of `vk` while `held` modifiers are down against
/// the configured chords. Panic wins if chords are identical — restoring
/// control is never the wrong answer.
pub fn classify(vk: u16, held: u8, config: &CaptureConfig) -> Option<Matched> {
    let hotkeys = [
        (config.panic_hotkey, Matched::Panic),
        (config.lock_cursor_hotkey, Matched::LockCursor),
        (config.send_window_hotkey, Matched::SendWindow),
    ];
    let mut matched = hotkeys.iter().filter(|(k, _)| combo_matches(k, vk, held));
    matched.next().map(|(_, matched)| *matched)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::input::state::SharedState;
    use yoink_platform::CaptureMode;

    const VK_H: u16 = 0x48;
    const VK_LCONTROL: u16 = 0xA2;
    const VK_LMENU: u16 = 0xA4;
    const VK_LSHIFT: u16 = 0xA0;
    const VK_LWIN: u16 = 0x5B;

    /// Simulates holding the given modifiers in `state`.
    fn hold(state: &SharedState, vks: &[u16]) {
        for &vk in vks {
            state.note_key(vk, true);
        }
    }

    #[test]
    fn panic_combo_matches_and_clears_swallow() {
        let state = SharedState::new();
        state.set_mode(CaptureMode::Swallow);
        hold(&state, &[VK_LCONTROL, VK_LMENU, VK_LSHIFT]);

        // Ctrl+Alt+Shift+H down with Swallow armed: matched, and the
        // callback's response (clear_swallow) restores local control in
        // the same callback — no engine round-trip (I2).
        assert_eq!(
            classify(VK_H, state.held_mask(), &state.hotkeys()),
            Some(Matched::Panic)
        );
        state.clear_swallow();
        assert!(!state.swallowing());

        // Both modifiers up restore the held mask — a later bare H
        // press must not match again.
        for vk in [VK_LCONTROL, VK_LMENU, VK_LSHIFT] {
            state.note_key(vk, false);
        }
        assert_eq!(state.held_mask(), 0);
        assert_eq!(classify(VK_H, state.held_mask(), &state.hotkeys()), None);
    }

    #[test]
    fn non_matching_chords_ignored() {
        let state = SharedState::new();
        let hotkeys = state.hotkeys();

        // Right key, one modifier short.
        hold(&state, &[VK_LCONTROL, VK_LMENU]);
        assert_eq!(classify(VK_H, state.held_mask(), &hotkeys), None);
        // Right key, an extra modifier held.
        hold(&state, &[VK_LSHIFT, VK_LWIN]);
        assert_eq!(classify(VK_H, state.held_mask(), &hotkeys), None);
        // Wrong key on the full chord.
        assert_eq!(classify(0x4A /* 'j' */, state.held_mask(), &hotkeys), None);

        // The lock-cursor chord (Ctrl+Alt+L) does match when held
        // exactly — it is not the panic chord, but it must not be
        // ignored either.
        let lock_state = SharedState::new();
        hold(&lock_state, &[VK_LCONTROL, VK_LMENU]);
        assert_eq!(
            classify(0x4C, lock_state.held_mask(), &hotkeys),
            Some(Matched::LockCursor)
        );
        assert_eq!(
            classify(0x57, lock_state.held_mask(), &hotkeys),
            Some(Matched::SendWindow)
        );
    }
}
