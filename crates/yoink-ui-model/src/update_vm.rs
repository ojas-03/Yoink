//! The card about new versions of Yoink, on the settings page (phase 8, P5-R2).

use yoink_core::{Snapshot, UpdateError, UpdateState, Version};

/// Where the installer is, for a copy that cannot change itself.
const RELEASES: &str = "github.com/ojas-03/Yoink/releases";

/// What the button of the card does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateAction {
    /// Asks for a newer version.
    Look,
    /// Loads the one that was found.
    Load,
    /// Starts anew with the one that is loaded.
    Restart,
}

/// What the card shows.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateViewModel {
    /// The version that runs.
    pub version: String,
    /// What is known about a newer one.
    pub text: String,
    /// It did not work.
    pub failed: bool,
    /// What the button says and does. `None` while there is nothing to press.
    pub action: Option<(&'static str, UpdateAction)>,
    /// How much of the new one is there, from 0 to 1.
    pub progress: Option<f32>,
}

impl UpdateViewModel {
    /// Builds it from a snapshot.
    pub fn from_snapshot(s: &Snapshot) -> Self {
        let failed = matches!(s.update, UpdateState::Failed(_));
        let mut progress = None;
        let (text, action) = match &s.update {
            UpdateState::Unknown => (
                "Yoink only asks GitHub for a newer version when you press the button.".to_owned(),
                Some(("Check for updates", UpdateAction::Look)),
            ),
            UpdateState::Looking => ("Asking GitHub…".to_owned(), None),
            UpdateState::Newest => (
                "This is the newest version.".to_owned(),
                Some(("Check again", UpdateAction::Look)),
            ),
            UpdateState::Found { version, can_load } => found(version, *can_load),
            UpdateState::Loading { version, percent } => {
                progress = Some(f32::from(*percent) / 100.0);
                (format!("Loading Yoink {version}, {percent} %"), None)
            }
            UpdateState::Ready(version) => (
                format!("Yoink {version} is loaded. It takes over when Yoink restarts."),
                Some(("Restart now", UpdateAction::Restart)),
            ),
            UpdateState::Failed(why) => (
                failure(*why).to_owned(),
                Some(("Try again", UpdateAction::Look)),
            ),
        };
        Self {
            version: format!("Yoink {}", Version::this()),
            text,
            failed,
            action,
            progress,
        }
    }
}

fn found(version: &Version, can_load: bool) -> (String, Option<(&'static str, UpdateAction)>) {
    if can_load {
        let text = format!("Yoink {version} is there. Yoink loads it, checks it and restarts.");
        (text, Some(("Update and restart", UpdateAction::Load)))
    } else {
        let text = format!(
            "Yoink {version} is there. This copy isn't installed, so it can't update itself. \
             Get Yoink-Setup.exe from {RELEASES}."
        );
        (text, Some(("Check again", UpdateAction::Look)))
    }
}

fn failure(why: UpdateError) -> &'static str {
    match why {
        UpdateError::Unreachable => {
            "GitHub can't be reached. Check this PC's internet connection, then try again."
        }
        UpdateError::NotOurs => "What came isn't signed by us, so nothing was changed.",
        UpdateError::NotSaved => "The new version can't be saved on this PC. Nothing was changed.",
        UpdateError::DidNotStart => "The new version didn't start, so this one is back.",
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use crate::test_support::snapshot;

    fn with(update: UpdateState) -> UpdateViewModel {
        let mut s = snapshot();
        s.update = update;
        UpdateViewModel::from_snapshot(&s)
    }

    fn new() -> Version {
        "9.8.7".parse().unwrap()
    }

    /// Before anybody has pressed the button, it says that nothing was asked.
    #[test]
    fn it_says_what_runs_and_waits_for_the_button() {
        let vm = with(UpdateState::Unknown);
        assert_eq!(vm.version, format!("Yoink {}", env!("CARGO_PKG_VERSION")));
        assert!(vm.text.contains("when you press the button"));
        assert_eq!(vm.action, Some(("Check for updates", UpdateAction::Look)));
        assert!(!vm.failed);
    }

    #[test]
    fn each_step_offers_the_next_one() {
        let action = |state| with(state).action.map(|(_, action)| action);
        let found = |can_load| UpdateState::Found {
            version: new(),
            can_load,
        };
        assert_eq!(action(UpdateState::Newest), Some(UpdateAction::Look));
        assert_eq!(action(found(true)), Some(UpdateAction::Load));
        let ready = UpdateState::Ready(new());
        assert_eq!(action(ready), Some(UpdateAction::Restart));
        // While it is busy there is nothing to press.
        assert_eq!(action(UpdateState::Looking), None);
        let loading = with(UpdateState::Loading {
            version: new(),
            percent: 45,
        });
        assert_eq!(loading.action, None);
        assert_eq!(loading.progress, Some(0.45));
        assert_eq!(loading.text, "Loading Yoink 9.8.7, 45 %");
        // One that must not change itself says where the installer is.
        let trial = with(found(false));
        assert!(trial.text.contains("9.8.7") && trial.text.contains(RELEASES));
        assert_ne!(trial.action.unwrap().1, UpdateAction::Load);
    }

    /// Whatever went wrong, it says so in words, and one can try again.
    #[test]
    fn a_failure_is_said() {
        let all = [
            UpdateError::Unreachable,
            UpdateError::NotOurs,
            UpdateError::NotSaved,
            UpdateError::DidNotStart,
        ];
        let mut texts: Vec<_> = all
            .into_iter()
            .map(|why| {
                let vm = with(UpdateState::Failed(why));
                assert!(vm.failed && vm.text.ends_with('.'));
                assert_eq!(vm.action, Some(("Try again", UpdateAction::Look)));
                vm.text
            })
            .collect();
        texts.dedup();
        assert_eq!(texts.len(), all.len());
    }
}
