//! Where this process keeps its data and what it calls itself.
//!
//! Normally that is the real setup: `%APPDATA%\Yoink` and
//! `%LOCALAPPDATA%\Yoink`, the default port, single-instance name `App`
//! and the window title "Yoink".
//!
//! `--data-dir <folder>` keeps everything in `<folder>\config` and
//! `<folder>\data` instead, so a copy on trial shares no identity,
//! settings or paired devices with the installed one. It claims a
//! single-instance name of its own; the port stays the default one.
//!
//! `--with-windows` is what Windows starts it with when its user signs in: without a
//! window, and nobody else can use this PC until somebody here says so (unless he wants
//! that). Only the real setup can be started that way.
//!
//! Debug builds only: a developer profile for running two instances on one
//! PC (for example a host and a guest). Set `YOINK_PROFILE=<name>` (letters,
//! digits, `-` or `_`, at most 32 characters) and the instance:
//!
//! - keeps its files in `%LOCALAPPDATA%\Yoink-dev\<name>\config` and
//!   `...\<name>\data`, so each profile has its own identity and settings;
//! - claims the single-instance name `App-<name>`;
//! - listens on a random free UDP port (shown in the "Others can join this
//!   PC..." hint on the rooms page; join with `127.0.0.1:<port>`);
//! - titles its window "Yoink (<name>)" (the title also names the tray
//!   icon and is how the window is hidden and shown).
//!
//! An invalid name is an error rather than silently falling back to the
//! real profile. Release builds ignore the variable.

use std::ffi::OsString;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::anyhow;
use yoink_core::{AppPaths, Autostart, EngineConfig, InputDevices, SecretStore, Updates};
use yoink_platform_windows::{GitHubReleases, WinAutostart, WinDisplays, WinUserRights};
#[cfg(not(feature = "update-test"))]
use {yoink_core::UPDATE_KEY, yoink_platform_windows::protected_place};

use crate::change::{NOT_UPDATED, UPDATED, new_beside};

/// The environment variable that selects a developer profile.
#[cfg(any(debug_assertions, test))]
pub const PROFILE_ENV: &str = "YOINK_PROFILE";

/// Longest accepted profile name.
#[cfg(any(debug_assertions, test))]
const MAX_PROFILE_CHARS: usize = 32;

/// The option that names one folder for all of this copy's files.
const DATA_DIR_OPTION: &str = "--data-dir";

/// The option that Windows starts it with.
const WITH_WINDOWS: &str = "--with-windows";

/// Suffix of the kernel-object names used for single-instance. The
/// `Local\` prefix makes the claim per user session (spec 3.1).
const INSTANCE_NAME: &str = "App";

/// The main window's title in the real profile.
const WINDOW_TITLE: &str = "Yoink";

/// Where this process keeps its files.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Place {
    /// The user's AppData folders.
    AppData,
    /// The folder given with [`DATA_DIR_OPTION`].
    Folder(PathBuf),
    /// A developer profile (debug builds only).
    #[cfg(any(debug_assertions, test))]
    Dev(String),
}

/// How this process runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// Name passed to `acquire_single_instance`.
    pub instance_name: String,
    /// The main window's title; also the tray tooltip.
    pub window_title: String,
    /// Windows has started it.
    pub by_windows: bool,
    /// It has just taken the place of an older version.
    pub updated: bool,
    /// It should have been changed for a newer one, which did not start.
    not_updated: bool,
    /// The options for another start of the same kind.
    pub args: Vec<OsString>,
    place: Place,
}

impl Launch {
    /// The real setup.
    pub fn production() -> Self {
        Self {
            instance_name: INSTANCE_NAME.to_owned(),
            window_title: WINDOW_TITLE.to_owned(),
            by_windows: false,
            updated: false,
            not_updated: false,
            args: Vec::new(),
            place: Place::AppData,
        }
    }

    /// The developer profile `name` (already validated).
    #[cfg(any(debug_assertions, test))]
    fn dev(name: &str) -> Self {
        Self {
            instance_name: format!("{INSTANCE_NAME}-{name}"),
            window_title: format!("{WINDOW_TITLE} ({name})"),
            by_windows: false,
            updated: false,
            not_updated: false,
            args: Vec::new(),
            place: Place::Dev(name.to_owned()),
        }
    }

    /// Everything in `folder`, one running copy per folder.
    fn in_folder(folder: PathBuf) -> Self {
        // A kernel-object name may not hold a path's backslashes.
        let mut hash = DefaultHasher::new();
        folder.to_string_lossy().to_lowercase().hash(&mut hash);
        Self {
            instance_name: format!("{INSTANCE_NAME}-{:016x}", hash.finish()),
            window_title: WINDOW_TITLE.to_owned(),
            by_windows: false,
            updated: false,
            not_updated: false,
            args: Vec::new(),
            place: Place::Folder(folder),
        }
    }

    /// What [`DATA_DIR_OPTION`] asks for, if it is given.
    fn from_args(mut args: impl Iterator<Item = OsString>) -> anyhow::Result<Option<Self>> {
        if !args.any(|arg| arg == DATA_DIR_OPTION) {
            return Ok(None);
        }
        args.next()
            .map(PathBuf::from)
            .filter(|folder| folder.is_absolute())
            .map(|folder| Some(Self::in_folder(folder)))
            .ok_or_else(|| anyhow!("{DATA_DIR_OPTION} needs the full path of a folder"))
    }

    /// The same, started with these options. Those about this one start do not count for
    /// the next.
    fn started_with(self, mut args: Vec<OsString>) -> Self {
        let mut take = |option: &str| {
            let before = args.len();
            args.retain(|arg| arg != option);
            args.len() < before
        };
        Self {
            by_windows: take(WITH_WINDOWS),
            updated: take(UPDATED),
            not_updated: take(NOT_UPDATED),
            args,
            ..self
        }
    }

    /// Reads the options, then [`PROFILE_ENV`] in debug builds; otherwise the real setup.
    pub fn from_env() -> anyhow::Result<Self> {
        let launch = Self::from_options()?;
        Ok(launch.started_with(std::env::args_os().skip(1).collect()))
    }

    fn from_options() -> anyhow::Result<Self> {
        if let Some(launch) = Self::from_args(std::env::args_os().skip(1))? {
            return Ok(launch);
        }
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

    /// Where this launch keeps its files.
    fn paths(&self) -> anyhow::Result<AppPaths> {
        let root = match &self.place {
            Place::AppData => {
                return AppPaths::detect()
                    .ok_or_else(|| anyhow!("cannot find the user's AppData folders"));
            }
            Place::Folder(folder) => folder.clone(),
            #[cfg(any(debug_assertions, test))]
            Place::Dev(name) => std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .ok_or_else(|| anyhow!("LOCALAPPDATA is not set"))?
                .join("Yoink-dev")
                .join(name),
        };
        Ok(AppPaths::with_root(root.join("config"), root.join("data")))
    }

    /// The engine configuration for this launch, with the real display
    /// enumeration (layout sync) and input stack (input sharing) wired
    /// in.
    pub fn engine_config(&self, secrets: Arc<dyn SecretStore>) -> anyhow::Result<EngineConfig> {
        let mut config = EngineConfig::production(self.paths()?, secrets);
        #[cfg(any(debug_assertions, test))]
        if matches!(self.place, Place::Dev(_)) {
            // Two profiles on one PC cannot share the default port.
            config.bind_addr.set_port(0);
        }
        config.displays = Some(Arc::new(WinDisplays::new()));
        config.rights = Arc::new(WinUserRights::new());
        config.by_windows = self.by_windows;
        config.autostart = self.autostart();
        config.updates = Some(self.updates());
        config.input = input_stack(&config.paths);
        Ok(config)
    }
}

impl Launch {
    /// New versions come from GitHub. Only a copy in a place that others cannot write to may
    /// change itself, or they could put something else there.
    fn updates(&self) -> Updates {
        let exe = std::env::current_exe().ok();
        #[cfg(not(feature = "update-test"))]
        let (releases, key, exe) = (
            GitHubReleases::default(),
            UPDATE_KEY,
            exe.and_then(|exe| protected_place(&exe)),
        );
        #[cfg(feature = "update-test")]
        let (releases, key) = (
            GitHubReleases::of(env!("YOINK_TEST_RELEASES")),
            include_str!(env!("YOINK_TEST_KEY")),
        );
        Updates {
            releases: Arc::new(releases),
            key: key.to_owned(),
            place: exe
                .filter(|_| !key.trim().is_empty())
                .map(|exe| new_beside(&exe)),
            failed: self.not_updated,
        }
    }

    /// Lets Windows start the real setup, and no copy on trial.
    fn autostart(&self) -> Option<Arc<dyn Autostart>> {
        let exe = std::env::current_exe().ok();
        let exe = exe.filter(|_| self.place == Place::AppData)?;
        Some(Arc::new(WinAutostart::new(exe, WITH_WINDOWS)))
    }
}

/// The Win32 input stack, or `None` — input sharing off, everything
/// else working — when it cannot start safely.
fn input_stack(paths: &AppPaths) -> Option<InputDevices> {
    // Without a guard nothing is taken off the screen.
    let this = std::env::current_exe().map(PathBuf::into_os_string);
    let guard = this.map_or_else(|_| Vec::new(), |this| vec![this, crate::GIVE_BACK.into()]);
    yoink_platform_windows::input_devices(paths.local_data_dir.clone(), guard)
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

    fn args(list: &[&str]) -> anyhow::Result<Option<Launch>> {
        Launch::from_args(list.iter().map(OsString::from))
    }

    #[test]
    fn a_data_folder_holds_everything_and_has_its_own_instance() {
        let launch = args(&["--other", "--data-dir", r"C:\Trial"])
            .unwrap()
            .unwrap();
        let paths = launch.paths().unwrap();
        assert_eq!(paths.config_dir, PathBuf::from(r"C:\Trial\config"));
        assert_eq!(paths.local_data_dir, PathBuf::from(r"C:\Trial\data"));
        assert_eq!(launch.window_title, "Yoink");
        assert_ne!(launch.instance_name, Launch::production().instance_name);
        assert!(!launch.instance_name.contains(r"\"));
        // The same folder, however it is written, is the same copy.
        let same = args(&["--data-dir", r"c:\TRIAL"]).unwrap().unwrap();
        assert_eq!(same.instance_name, launch.instance_name);
        let other = args(&["--data-dir", r"C:\Trial2"]).unwrap().unwrap();
        assert_ne!(other.instance_name, launch.instance_name);
    }

    #[test]
    fn a_data_folder_must_be_a_full_path() {
        assert_eq!(args(&[]).unwrap(), None);
        assert_eq!(args(&["--other"]).unwrap(), None);
        for bad in [
            &["--data-dir"][..],
            &["--data-dir", "Trial"],
            &["--data-dir", ""],
        ] {
            assert!(args(bad).is_err(), "{bad:?}");
        }
    }

    /// A new version starts as this one was started, but for what was only about that start.
    #[test]
    fn the_next_start_has_the_same_options() {
        let all = ["--data-dir", r"C:\Trial", "--with-windows"].map(OsString::from);
        let launch = args(&["--data-dir", r"C:\Trial"]).unwrap().unwrap();
        let launch = launch.started_with(all.to_vec());
        assert!(launch.by_windows && !launch.updated && !launch.not_updated);
        assert_eq!(launch.args, all[..2]);
        let updated = Launch::production().started_with(vec![UPDATED.into()]);
        assert!(updated.updated && updated.args.is_empty());
        let back = Launch::production().started_with(vec![NOT_UPDATED.into()]);
        assert!(back.updates().failed && !updated.updates().failed);
    }

    /// The tests run from a folder that everybody can write to.
    #[test]
    fn a_copy_that_is_not_installed_does_not_change_itself() {
        assert_eq!(Launch::production().updates().place, None);
    }

    /// What Windows starts is the installed Yoink. A copy on trial must not change that.
    #[test]
    fn only_the_real_setup_starts_with_windows() {
        assert!(Launch::production().autostart().is_some());
        let trial = args(&["--data-dir", r"C:\Trial"]).unwrap().unwrap();
        assert!(trial.autostart().is_none());
        assert!(Launch::dev("host").autostart().is_none());
    }

    #[test]
    fn production_uses_the_real_names() {
        let launch = Launch::production();
        assert_eq!(launch.instance_name, "App");
        assert_eq!(launch.window_title, "Yoink");
    }
}
