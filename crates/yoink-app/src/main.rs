//! The Yoink application entry point (spec 3.1): claim the single
//! instance, start the core engine, then run the GPUI shell.
#![forbid(unsafe_code)]

mod app;

use yoink_platform_windows::acquire_single_instance;

/// Suffix of the kernel-object names used for single-instance. The
/// `Local\` prefix makes the claim per user session (spec 3.1).
const INSTANCE_NAME: &str = "App";

fn main() -> anyhow::Result<()> {
    let Some(instance) = acquire_single_instance(INSTANCE_NAME)? else {
        // A running instance owns the name and was signaled to focus.
        return Ok(());
    };
    let core = yoink_core::CoreHandle::spawn();
    app::run(core, instance)
}
