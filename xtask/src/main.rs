//! Developer and CI commands. `cargo xtask ci` runs every check CI runs.
#![forbid(unsafe_code)]

mod ci;

use std::process::ExitCode;

const USAGE: &str = "\
xtask - developer and CI commands

USAGE:
    cargo xtask <COMMAND>

COMMANDS:
    ci    Run every check CI runs: fmt, clippy, tests, deny, release build.
          Set YOINK_XTASK_DRY_RUN=1 to print the steps without running them.
";

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        Some("ci") => match ci::run_ci() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprint!("{USAGE}");
            ExitCode::FAILURE
        }
    }
}
