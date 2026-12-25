//! Hook liveness probes (phase-3 §1.3, extending ADR 0001 decision 5).
//!
//! Every `PROBE_INTERVAL_MS` the input thread injects two magic-tagged
//! events — an absolute `VIRTUALDESK` mouse move (`PROBE_MAGIC`) and a
//! key-down+key-up of an unassigned VK (`PROBE_KEY_MAGIC`) — and arms
//! the matching slot here. Each hook callback consumes its own probe;
//! a hook that real input has reached since the last round works and
//! needs none. One that stops answering accumulates misses, and
//! `PROBE_MISSES_MAX` misses on *either* hook reinstalls both. The
//! keyboard probe matters: a `WH_KEYBOARD_LL` removed while the mouse
//! hook lives would silently kill the panic hotkey (I2).
//!
//! [`ProbeState`] is pure — the Win32 side (`hooks.rs`) only injects,
//! reads the seen flags and acts on the verdict.

use super::state::PROBE_MISSES_MAX;

/// What [`ProbeState::evaluate`] decided for a finished probe round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeVerdict {
    /// Both armed hooks answered, or their probes could not be injected
    /// (a `SendInput` failure is inconclusive — secure desktop, UIPI —
    /// and never counts as a miss).
    Healthy,
    /// One hook missed `PROBE_MISSES_MAX` probes: reinstall both.
    Rehook,
}

/// One hook's half of the probe round.
#[derive(Debug, Default)]
struct HookProbe {
    /// A probe is in flight for this hook.
    armed: bool,
    /// Consecutive missed rounds.
    misses: u32,
}

/// Per-hook probe bookkeeping: which probes are armed and how many
/// rounds each hook has missed in a row.
#[derive(Debug, Default)]
pub struct ProbeState {
    /// The mouse hook's half.
    mouse: HookProbe,
    /// The keyboard hook's half.
    key: HookProbe,
}

impl ProbeState {
    /// A fresh state with nothing armed.
    pub const fn new() -> Self {
        Self {
            mouse: HookProbe {
                armed: false,
                misses: 0,
            },
            key: HookProbe {
                armed: false,
                misses: 0,
            },
        }
    }

    /// Arms the probe round: `mouse_sent`/`key_sent` report which
    /// `SendInput` calls succeeded — a failed send is inconclusive
    /// (secure desktop, UIPI) and leaves that hook unarmed rather than
    /// counting a miss.
    pub fn arm(&mut self, mouse_sent: bool, key_sent: bool) {
        self.mouse.armed = mouse_sent;
        self.key.armed = key_sent;
    }

    /// Real input has reached these hooks since the last round: they
    /// work, and what they missed before no longer counts.
    pub fn working(&mut self, mouse: bool, key: bool) {
        for (works, hook) in [(mouse, &mut self.mouse), (key, &mut self.key)] {
            if works {
                hook.misses = 0;
            }
        }
    }

    /// Whether any probe is still in flight.
    pub fn pending(&self) -> bool {
        self.mouse.armed || self.key.armed
    }

    /// Closes the round: `mouse_seen`/`key_seen` report whether each
    /// callback consumed its probe before the deadline. A hook that
    /// answered resets its miss count; a missing one accumulates a miss.
    /// `PROBE_MISSES_MAX` misses on either hook returns
    /// [`ProbeVerdict::Rehook`].
    pub fn evaluate(&mut self, mouse_seen: bool, key_seen: bool) -> ProbeVerdict {
        for (armed, seen, misses) in [
            (self.mouse.armed, mouse_seen, &mut self.mouse.misses),
            (self.key.armed, key_seen, &mut self.key.misses),
        ] {
            if !armed {
                continue;
            }
            if seen {
                *misses = 0;
            } else {
                *misses += 1;
            }
        }
        self.mouse.armed = false;
        self.key.armed = false;
        if self.mouse.misses >= PROBE_MISSES_MAX || self.key.misses >= PROBE_MISSES_MAX {
            ProbeVerdict::Rehook
        } else {
            ProbeVerdict::Healthy
        }
    }

    /// Clears the miss counts after the hooks were reinstalled — the
    /// first probe of the new hooks starts a clean count.
    pub fn reset(&mut self) {
        self.mouse.misses = 0;
        self.key.misses = 0;
        self.mouse.armed = false;
        self.key.armed = false;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn three_missed_probes_rehook_and_zero_sendinput_inconclusive() {
        let mut probes = ProbeState::new();
        probes.arm(true, true);
        assert!(probes.pending());
        assert_eq!(probes.evaluate(false, false), ProbeVerdict::Healthy);
        probes.arm(true, true);
        assert_eq!(probes.evaluate(false, false), ProbeVerdict::Healthy);
        probes.arm(true, true);
        // Third consecutive miss on both hooks: reinstall.
        assert_eq!(probes.evaluate(false, false), ProbeVerdict::Rehook);
        probes.reset();
        assert!(!probes.pending());

        // SendInput returning 0 (secure desktop, UIPI) is inconclusive:
        // the unsent side stays unarmed and cannot accumulate a miss,
        // while the sent side still counts.
        probes.arm(false, true);
        assert_eq!(probes.evaluate(false, false), ProbeVerdict::Healthy);
        probes.arm(false, true);
        assert_eq!(probes.evaluate(false, false), ProbeVerdict::Healthy);
        probes.arm(false, true);
        // Three misses, but only on the keyboard side — still a rehook:
        // a dead keyboard hook silently kills the panic hotkey.
        assert_eq!(probes.evaluate(false, false), ProbeVerdict::Rehook);

        // Neither sent: nothing armed, nothing counted.
        probes.reset();
        probes.arm(false, false);
        assert!(!probes.pending());
        assert_eq!(probes.evaluate(false, false), ProbeVerdict::Healthy);
    }

    /// While the user moves the mouse only the keyboard hook is probed,
    /// and the mouse hook's misses are forgotten.
    #[test]
    fn a_hook_reached_by_real_input_counts_as_working() {
        let mut probes = ProbeState::new();
        for _ in 0..PROBE_MISSES_MAX - 1 {
            probes.arm(true, true);
            assert_eq!(probes.evaluate(false, true), ProbeVerdict::Healthy);
        }
        probes.working(true, false);
        probes.arm(false, true);
        assert_eq!(probes.evaluate(false, true), ProbeVerdict::Healthy);
        // It starts from zero when it stops answering again.
        for _ in 0..PROBE_MISSES_MAX - 1 {
            probes.arm(true, true);
            assert_eq!(probes.evaluate(false, true), ProbeVerdict::Healthy);
        }
        probes.arm(true, true);
        assert_eq!(probes.evaluate(false, true), ProbeVerdict::Rehook);
    }

    #[test]
    fn removed_keyboard_hook_reinstalled_while_mouse_probes_pass() {
        let mut probes = ProbeState::new();
        // The mouse hook answers every round; the keyboard hook never
        // does — as after an external UnhookWindowsHookEx of the
        // keyboard hook alone.
        for round in 0..PROBE_MISSES_MAX - 1 {
            probes.arm(true, true);
            assert_eq!(probes.evaluate(true, false), ProbeVerdict::Healthy);
            let _ = round;
        }
        probes.arm(true, true);
        // The keyboard side hits the miss bound even though the mouse
        // side never missed: either hook alone justifies a reinstall.
        assert_eq!(probes.evaluate(true, false), ProbeVerdict::Rehook);
        probes.reset();

        // Post-rehook both probes are consumed again.
        probes.arm(true, true);
        assert_eq!(probes.evaluate(true, true), ProbeVerdict::Healthy);
        probes.arm(true, true);
        assert_eq!(probes.evaluate(true, true), ProbeVerdict::Healthy);
    }
}
