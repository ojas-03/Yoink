//! The Yoink application entry point (spec 3.1): claim the single
//! instance, start the core engine, then run the GPUI shell.
//!
//! Debug builds accept `YOINK_PROFILE=<name>` to run several instances on
//! one PC; see [`profile`]. `YOINK_LOG=<filter>` (for example `info` or
//! `yoink_core=debug`) appends diagnostics to `logs\yoink.log` under the
//! local data dir; logging is off without it.
// A release exe is a GUI app: no console window is spawned alongside
// it. Debug builds keep the console for `set YOINK_LOG=…` runs.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![forbid(unsafe_code)]

mod app;
mod change;
mod profile;
mod state;
mod ui;
mod views;

use std::fs::OpenOptions;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tracing_subscriber::EnvFilter;
use yoink_core::{AppPaths, UpdateState};
use yoink_platform_windows::{
    DpapiSecretStore, acquire_single_instance, ask_to_quit, show_icon, show_version, start_nobody,
};

use crate::state::Ended;

/// How long the closed app waits for the engine to clean up. It takes
/// well under a second unless another app blocks the clipboard.
const ENGINE_STOP_LIMIT: Duration = Duration::from_secs(4);

/// With this option it does nothing but wait until the Yoink that has started it
/// is gone, and then give back the windows that one had taken off the screen. So
/// none is lost when Yoink crashes or is killed (I10).
const GIVE_BACK: &str = "--give-back";

/// With this one it asks the Yoink that is running to quit, and ends when that is gone.
const QUIT: &str = "--quit";
/// How long that may take. It leaves its room first, and may have to ask its user.
const QUIT_LIMIT: Duration = Duration::from_secs(30);

/// How long a new version waits for the name of this one.
const NAME_LIMIT: Duration = Duration::from_secs(2);

/// With this one it takes away what Yoink has set up in Windows for each user, before it
/// is removed from this PC.
const REMOVE_ALL: &str = "--remove-all";

fn main() -> anyhow::Result<()> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == GIVE_BACK)
    {
        yoink_platform_windows::give_back_when_alone();
        return Ok(());
    }
    let launch = profile::Launch::from_env()?;
    if let Some(done) = for_the_installer(&launch) {
        std::process::exit(i32::from(!done));
    }
    let Some(instance) = acquire_single_instance(&launch.instance_name)? else {
        // A running instance owns the name and was signaled to focus.
        return Ok(());
    };
    let config = launch.engine_config(Arc::new(DpapiSecretStore))?;
    init_logging(&config.paths);
    if config.input.is_none() {
        tracing::warn!("input sharing is off: the input stack could not start");
    }
    let core = yoink_core::CoreHandle::spawn_with(config);
    let engine = core.clone();
    if launch.updated {
        show_version(env!("CARGO_PKG_VERSION"));
        show_icon();
    }
    change::forget_the_old();
    let ended = app::run(core, instance, &launch);
    let is_loaded = matches!(engine.snapshot().update, UpdateState::Ready(_));
    if !engine.stop(ENGINE_STOP_LIMIT) {
        tracing::warn!("the engine did not stop in time");
    }
    match ended? {
        Ended::ForUpdate => {
            // The new one takes over the name of this one.
            ask_to_quit(&launch.instance_name, "", NAME_LIMIT);
            change::change_over(&launch.args);
        }
        Ended::Quit if is_loaded => change::forget_the_new(),
        Ended::Quit => {}
    }
    Ok(())
}

/// What the installer needs from this program besides starting it. `None` when it is not
/// asked for anything; otherwise whether that is done.
fn for_the_installer(launch: &profile::Launch) -> Option<bool> {
    let asked = |option: &str| std::env::args_os().any(|arg| arg == option);
    if asked(QUIT) {
        let (name, title) = (&launch.instance_name, &launch.window_title);
        return Some(ask_to_quit(name, title, QUIT_LIMIT));
    }
    asked(REMOVE_ALL).then(|| start_nobody().is_ok())
}

/// Diagnostics (spec 4.4): events matching `YOINK_LOG` append to
/// `logs\yoink.log` under the local data dir. Without the variable a
/// sparse `yoink=info` default runs — field-test builds must always
/// leave a log to send back; `YOINK_LOG=off` silences it. A previous
/// run's log past the cap is rolled to `yoink.prev.log` first; a log
/// that cannot be opened leaves logging off and the app runs
/// regardless.
fn init_logging(paths: &AppPaths) {
    let filter = match std::env::var("YOINK_LOG") {
        Ok(f) => f,
        Err(_) if cfg!(debug_assertions) => "yoink=debug,warn".to_string(),
        Err(_) => "yoink=info".to_string(),
    };
    let dir = paths.local_data_dir.join("logs");
    let log = dir.join("yoink.log");
    const LOG_CAP_BYTES: u64 = 8 * 1024 * 1024;
    if std::fs::metadata(&log).is_ok_and(|m| m.len() > LOG_CAP_BYTES) {
        // Windows rename refuses an existing destination.
        let prev = dir.join("yoink.prev.log");
        let _ = std::fs::remove_file(&prev);
        let _ = std::fs::rename(&log, prev);
    }
    let Ok(file) = std::fs::create_dir_all(&dir)
        .and_then(|()| OpenOptions::new().create(true).append(true).open(&log))
    else {
        return;
    };
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(filter))
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .init();
}
