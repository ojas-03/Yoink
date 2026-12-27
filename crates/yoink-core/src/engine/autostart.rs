//! Whether Windows starts Yoink, and what follows from that: nobody may be in front of
//! this PC then, so nobody else gets in at first.

use std::sync::Arc;

use yoink_platform::{Autostart, StartState};

use super::Engine;
use super::net::NetEvent;
use crate::contract::Notice;

pub(super) struct Start {
    windows: Option<Arc<dyn Autostart>>,
    pub(super) state: StartState,
    /// Windows has started this Yoink.
    by_windows: bool,
    /// Nobody here has said since then that others may use this PC.
    held_back: bool,
}

impl Start {
    pub(super) fn new(windows: Option<Arc<dyn Autostart>>, by_windows: bool) -> Self {
        Self {
            windows,
            state: StartState::Off,
            by_windows,
            held_back: false,
        }
    }
}

impl Engine {
    /// Whether others may use this PC, as far as that does not depend on which one.
    pub(super) fn lets_in(&self) -> bool {
        self.settings.allow_control && !self.start.held_back
    }

    /// Once, at the beginning.
    pub(super) fn look_at_start(&mut self) {
        let open = self.settings.open_after_start || !self.settings.allow_control;
        if self.start.by_windows && !open {
            self.start.held_back = true;
            self.raise(Notice::OthersKeptOut);
        }
        self.ask_windows(None);
    }

    /// Somebody here has said whether others may use this PC.
    pub(super) fn allowed_by_hand(&mut self) {
        if std::mem::take(&mut self.start.held_back) {
            self.view.notices.retain(|n| *n != Notice::OthersKeptOut);
            self.dirty = true;
        }
    }

    pub(super) fn start_with_windows(&mut self, on: bool) {
        self.ask_windows(Some(on));
    }

    /// Changes it if that is wanted, and asks how it is now.
    fn ask_windows(&self, wanted: Option<bool>) {
        let Some(windows) = self.start.windows.clone() else {
            return;
        };
        let net = self.net_tx.clone();
        tokio::spawn(async move {
            let asked = tokio::task::spawn_blocking(move || {
                if let Some(Err(error)) = wanted.map(|on| windows.set(on)) {
                    tracing::warn!(%error, "Windows does not change whether it starts Yoink");
                }
                windows.state()
            });
            if let Ok(state) = asked.await {
                // An engine that has stopped does not need it.
                let _ = net.send(NetEvent::Start { state, wanted }).await;
            }
        });
    }

    pub(super) fn on_start_state(&mut self, state: StartState, wanted: Option<bool>) {
        self.start.state = state;
        self.dirty = true;
        if wanted.is_some_and(|on| on != (state == StartState::On)) {
            self.raise(Notice::StartNotChanged);
        }
    }
}
