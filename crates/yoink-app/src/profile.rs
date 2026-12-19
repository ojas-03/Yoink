//! Where this process keeps its data and what it calls itself.
//!
//! Release builds always use the real setup: `%APPDATA%\Yoink` and
//! `%LOCALAPPDATA%\Yoink`, the default port, single-instance name `App`
//! and the window title "Yoink".
//!
//! Debug builds only: a developer profile for running two instances on one
//! PC (for example a host and a guest). Set `YOINK_PROFILE=<name>` (letters,
//! digits, `-` or `_`, at most 32 characters) and the instance:
//!
//! - keeps its files in `%LOCALAPPDATA%\Yoink-dev\<name>\config` and
//!   `...\<name>\data`, so each profile has its own identity and settings;
//! - claims the single-instance name `App-<name>`;
//! - listens on a random free UDP port (shown in the "Others can join this
//!   PC..." hint on the home screen; join with `127.0.0.1:<port>`);
//! - titles its window "Yoink (<name>)" (the title also names the tray
//!   icon and is how the window is hidden and shown).
//!
//! An invalid name is an error rather than silently falling back to the
//! real profile. Release builds ignore the variable.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::anyhow;
use yoink_core::{AppPaths, EngineConfig, InputDevices, SecretStore};
use yoink_platform_windows::WinDisplays;

/// The environment variable that selects a developer profile.
#[cfg(any(debug_assertions, test))]
pub const PROFILE_ENV: &str = "YOINK_PROFILE";

/// Longest accepted profile name.
#[cfg(any(debug_assertions, test))]
const MAX_PROFILE_CHARS: usize = 32;

/// Suffix of the kernel-object names used for single-instance. The
/// `Local\` prefix makes the claim per user session (spec 3.1).
const INSTANCE_NAME: &str = "App";

/// The main window's title in the real profile.
const WINDOW_TITLE: &str = "Yoink";

/// How this process runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// Name passed to `acquire_single_instance`.
    pub instance_name: String,
    /// The main window's title; also the tray tooltip.
    pub window_title: String,
    /// The developer profile in use, if any (debug builds only).
    dev_profile: Option<String>,
}

impl Launch {
    /// The real setup (the only one in release builds).
    pub fn production() -> Self {
        Self {
            instance_name: INSTANCE_NAME.to_owned(),
            window_title: WINDOW_TITLE.to_owned(),
            dev_profile: None,
        }
    }

    /// The developer profile `name` (already validated).
    #[cfg(any(debug_assertions, test))]
    fn dev(name: &str) -> Self {
        Self {
            instance_name: format!("{INSTANCE_NAME}-{name}"),
            window_title: format!("{WINDOW_TITLE} ({name})"),
            dev_profile: Some(name.to_owned()),
        }
    }

    /// Reads [`PROFILE_ENV`] in debug builds; always the real setup in
    /// release builds.
    pub fn from_env() -> anyhow::Result<Self> {
        #[cfg(debug_assertions)]
        if let Some(raw) = std::env::var_os(PROFILE_ENV) {
            return raw
                .to_str()
                .and_then(valid_profile_name)
                .map(Self::dev)
                .ok_or_else(|| {
                    anyhow!(
                        "{PROFILE_ENV} must be 1 to {MAX_PROFILE_CHARS} letters, digits, '-' or '_'"
                    )
                });
        }
        Ok(Self::production())
    }

    /// The engine configuration for this launch, with the real display
    /// enumeration (layout sync) and input stack (input sharing) wired
    /// in.
    pub fn engine_config(&self, secrets: Arc<dyn SecretStore>) -> anyhow::Result<EngineConfig> {
        let Some(name) = &self.dev_profile else {
            let paths = AppPaths::detect()
                .ok_or_else(|| anyhow!("cannot find the user's AppData folders"))?;
            let mut config = EngineConfig::production(paths, secrets);
            config.displays = Some(Arc::new(WinDisplays::new()));
            config.input = input_stack(&config.paths);
            return Ok(config);
        };
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("LOCALAPPDATA is not set"))?;
        let root = local.join("Yoink-dev").join(name);
        let mut config = EngineConfig::production(
            AppPaths::with_root(root.join("config"), root.join("data")),
            secrets,
        );
        // Two profiles on one PC cannot share the default port.
        config.bind_addr.set_port(0);
        config.displays = Some(Arc::new(WinDisplays::new()));
        config.input = input_stack(&config.paths);
        Ok(config)
    }
}

/// The Win32 input stack, or `None` — input sharing off, everything
/// else working — when it cannot start safely.
fn input_stack(paths: &AppPaths) -> Option<InputDevices> {
    yoink_platform_windows::input_devices(paths.local_data_dir.clone())
        .inspect_err(|e| {
            tracing::warn!(error = %e, "input sharing is off: session notifications could not start");
        })
        .ok()
}

/// `raw` if it is a usable profile name: 1 to 32 ASCII letters, digits,
/// `-` or `_` (it becomes a folder name and part of a kernel-object name).
#[cfg(any(debug_assertions, test))]
pub fn valid_profile_name(raw: &str) -> Option<&str> {
    let ok = !raw.is_empty()
        && raw.len() <= MAX_PROFILE_CHARS
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    ok.then_some(raw)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn profile_names_are_folder_and_kernel_object_safe() {
        assert_eq!(valid_profile_name("host"), Some("host"));
        assert_eq!(valid_profile_name("guest_2-b"), Some("guest_2-b"));
        assert_eq!(valid_profile_name(""), None);
        assert_eq!(valid_profile_name(r"..\evil"), None);
        assert_eq!(valid_profile_name("a/b"), None);
        assert_eq!(valid_profile_name("has space"), None);
        assert_eq!(valid_profile_name("é"), None);
        assert_eq!(valid_profile_name(&"x".repeat(33)), None);
        assert!(valid_profile_name(&"x".repeat(32)).is_some());
    }

    #[test]
    fn dev_profile_gets_its_own_names_and_a_random_port() {
        let launch = Launch::dev("host");
        assert_eq!(launch.instance_name, "App-host");
        assert_eq!(launch.window_title, "Yoink (host)");
        if std::env::var_os("LOCALAPPDATA").is_some() {
            let config = launch
                .engine_config(Arc::new(yoink_platform_windows::DpapiSecretStore))
                .unwrap();
            assert_eq!(config.bind_addr.port(), 0);
            // Input sharing is wired in: the real stack starts here.
            assert!(config.input.is_some());
            assert!(
                config.paths.config_toml().starts_with(
                    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap())
                        .join("Yoink-dev")
                        .join("host")
                        .join("config")
                )
            );
        }
    }

    #[test]
    fn production_uses_the_real_names() {
        let launch = Launch::production();
        assert_eq!(launch.instance_name, "App");
        assert_eq!(launch.window_title, "Yoink");
    }
}
