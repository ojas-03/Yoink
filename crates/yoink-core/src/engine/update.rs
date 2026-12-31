//! A newer version of Yoink, once the user asks for one. The work is in [`crate::update`].

use std::ops::ControlFlow;

use super::Engine;
use super::net::NetEvent;
use crate::update::{self, UpdateError, UpdateState, Updates, Version};

#[derive(Default)]
pub(super) struct Update {
    from: Option<Updates>,
    pub(super) state: UpdateState,
}

impl Update {
    pub(super) fn new(from: Option<Updates>) -> Self {
        let failed = from.as_ref().is_some_and(|from| from.failed);
        let state = if failed {
            UpdateState::Failed(UpdateError::DidNotStart)
        } else {
            UpdateState::Unknown
        };
        Self { from, state }
    }
}

impl Engine {
    /// The user wants to know whether there is a newer version.
    pub(super) fn look_for_update(&mut self) {
        let from = self.update.from.clone();
        let Some(from) = from.filter(|_| !self.update.state.is_busy()) else {
            return;
        };
        self.on_update(UpdateState::Looking);
        let net = self.net_tx.clone();
        tokio::task::spawn_blocking(move || {
            let state = match update::look(from.releases.as_ref(), &Version::this()) {
                Ok(Some(version)) => UpdateState::Found {
                    version,
                    can_load: from.place.is_some(),
                },
                Ok(None) => UpdateState::Newest,
                Err(why) => UpdateState::Failed(why),
            };
            // An engine that has stopped does not need it.
            let _ = net.blocking_send(NetEvent::Update(state));
        });
    }

    /// He wants the one that was found.
    pub(super) fn load_update(&mut self) {
        let UpdateState::Found { version, .. } = self.update.state.clone() else {
            return;
        };
        let Some(from) = self.update.from.clone() else {
            return;
        };
        let Some(place) = from.place else {
            return;
        };
        let loading = {
            let version = version.clone();
            move |percent| UpdateState::Loading {
                version: version.clone(),
                percent,
            }
        };
        self.on_update(loading(0));
        let net = self.net_tx.clone();
        tokio::task::spawn_blocking(move || {
            let mut said = 0;
            let mut progress = |part: f32| {
                let percent = (part * 100.0) as u8;
                if percent == said {
                    return ControlFlow::Continue(());
                }
                said = percent;
                match net.blocking_send(NetEvent::Update(loading(percent))) {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(_) => ControlFlow::Break(()),
                }
            };
            let releases = from.releases.as_ref();
            let state = match update::load(releases, &from.key, &version, &place, &mut progress) {
                Ok(()) => UpdateState::Ready(version),
                Err(why) => UpdateState::Failed(why),
            };
            let _ = net.blocking_send(NetEvent::Update(state));
        });
    }

    pub(super) fn on_update(&mut self, state: UpdateState) {
        self.update.state = state;
        self.dirty = true;
    }
}
