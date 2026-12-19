//! The Yoink application entry point (spec 3.1): claim the single
//! instance, start the core engine, then run the GPUI shell.
//!
//! Debug builds accept `YOINK_PROFILE=<name>` to run several instances on
//! one PC; see [`profile`]. `YOINK_LOG=<filter>` (for example `info` or
//! `yoink_core=debug`) appends diagnostics to `logs\yoink.log` under the
//! local data dir; logging is off without it.
#![forbid(unsafe_code)]

mod app;
mod profile;
mod state;
mod ui;
mod views;

use std::fs::OpenOptions;
use std::sync::{Arc, Mutex};

use tracing_subscriber::EnvFilter;
use yoink_core::AppPaths;
use yoink_platform_windows::{DpapiSecretStore, acquire_single_instance};

fn main() -> anyhow::Result<()> {
    let launch = profile::Launch::from_env()?;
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
    app::run(core, instance, launch.window_title)
}

/// Opt-in diagnostics (spec 4.4): with `YOINK_LOG` set, events matching
/// its filter append to `logs\yoink.log` under the local data dir. A log
/// that cannot be opened leaves logging off; the app runs regardless.
fn init_logging(paths: &AppPaths) {
    let Ok(filter) = std::env::var("YOINK_LOG") else {
        return;
    };
    let dir = paths.local_data_dir.join("logs");
    let Ok(file) = std::fs::create_dir_all(&dir).and_then(|()| {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("yoink.log"))
    }) else {
        return;
    };
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(filter))
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .init();
}
