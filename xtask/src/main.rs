//! Developer and CI commands. `cargo xtask ci` runs every check CI runs;
//! `cargo xtask release` builds the installer and the zip. `key` and `sign` are
//! for the owner, who signs what updates itself.
#![forbid(unsafe_code)]

mod ci;
mod release;
mod updates;

use std::process::ExitCode;

const USAGE: &str = "\
xtask - developer and CI commands

USAGE:
    cargo xtask <COMMAND>

COMMANDS:
    ci    Run every check CI runs: fmt, clippy, tests, deny, release build.
          Set YOINK_XTASK_DRY_RUN=1 to print the steps without running them.
    release --version X.Y.Z
          Build yoink-app with a static C runtime and write
          dist/Yoink-Setup.exe, dist/yoink-X.Y.Z-windows-x64.zip,
          dist/yoink-app.exe and dist/SHA256SUMS.txt. X.Y.Z must equal the workspace version.
          Needs Inno Setup 6.7; YOINK_ISCC says where its ISCC.exe is if it
          is not in its usual folder. Honours YOINK_XTASK_DRY_RUN.
    key [--file PATH]
          Once, by the owner: make the key that updates are signed with. It
          asks for a passphrase. The secret half goes into PATH, or into
          Yoink-Key in the user's folder.
    sign --version X.Y.Z [--file PATH]
          Sign the program of the draft release vX.Y.Z on GitHub, so that
          installed Yoinks take it. It asks for the passphrase.
";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("ci") => report(ci::run_ci()),
        Some("release") => report(release::run_release(args)),
        Some("key") => report(updates::run_key(args, release::root())),
        Some("sign") => report(updates::run_sign(args, release::root())),
        _ => {
            eprint!("{USAGE}");
            ExitCode::FAILURE
        }
    }
}

fn report(result: Result<(), impl std::fmt::Display>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
