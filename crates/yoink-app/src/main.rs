//! The Yoink application entry point (spec 3.1): claim the single
//! instance, start the core engine, then run the GPUI shell.
//!
//! Debug builds accept `YOINK_PROFILE=<name>` to run several instances on
//! one PC; see [`profile`].
#![forbid(unsafe_code)]

mod app;
mod profile;
mod state;
mod ui;
mod views;

use std::sync::Arc;

use yoink_platform_windows::{DpapiSecretStore, acquire_single_instance};

fn main() -> anyhow::Result<()> {
    let launch = profile::Launch::from_env()?;
    let Some(instance) = acquire_single_instance(&launch.instance_name)? else {
        // A running instance owns the name and was signaled to focus.
        return Ok(());
    };
    let config = launch.engine_config(Arc::new(DpapiSecretStore))?;
    let core = yoink_core::CoreHandle::spawn_with(config);
    app::run(core, instance, launch.window_title)
}
