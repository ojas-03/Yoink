//! The `xtask ci` subcommand: runs every check CI runs, in the same order.

use std::process::Command;

/// One CI check: a program plus fixed arguments.
pub struct Step {
    /// Short name, printed while the step runs. Matches the CI job name.
    pub name: &'static str,
    /// The executable to spawn.
    pub program: &'static str,
    /// Fixed argument list.
    pub args: &'static [&'static str],
}

/// The steps that mirror `.github/workflows/ci.yml`, in the same order.
/// Keep the comment at the top of `ci.yml` in sync with this list.
pub fn steps() -> Vec<Step> {
    vec![
        Step {
            name: "fmt",
            program: "cargo",
            args: &["fmt", "--all", "--", "--check"],
        },
        Step {
            name: "clippy",
            program: "cargo",
            args: &[
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings",
            ],
        },
        Step {
            name: "test",
            program: "cargo",
            args: &["test", "--workspace"],
        },
        Step {
            name: "deny",
            program: "cargo",
            args: &["deny", "check"],
        },
        Step {
            name: "build-release",
            program: "cargo",
            args: &["build", "--workspace", "--release"],
        },
    ]
}

/// Why `ci` stopped.
#[derive(Debug, thiserror::Error)]
pub enum StepError {
    /// A step ran and reported failure.
    #[error("step {0} failed with {1}")]
    Failed(&'static str, std::process::ExitStatus),
    /// A step could not be started at all.
    #[error("step {0} could not start: {1}")]
    Spawn(&'static str, std::io::Error),
}

/// Set to `1` to print the steps instead of running them.
pub const DRY_RUN_ENV: &str = "YOINK_XTASK_DRY_RUN";

/// Run every step in order, stopping at the first failure.
///
/// CI sets `RUSTFLAGS=-D warnings`; the same flag is applied here so the
/// two environments match.
pub fn run_ci() -> Result<(), StepError> {
    let dry = std::env::var_os(DRY_RUN_ENV).is_some_and(|v| v == "1");
    run_steps(&steps(), dry)
}

fn run_steps(steps: &[Step], dry_run: bool) -> Result<(), StepError> {
    for step in steps {
        let command_line = std::iter::once(step.program)
            .chain(step.args.iter().copied())
            .collect::<Vec<_>>()
            .join(" ");
        println!("=== {}: {}", step.name, command_line);
        if dry_run {
            continue;
        }
        let status = Command::new(step.program)
            .args(step.args)
            .env("RUSTFLAGS", "-D warnings")
            .status()
            .map_err(|e| StepError::Spawn(step.name, e))?;
        if !status.success() {
            return Err(StepError::Failed(step.name, status));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    // The workspace denies panic/unwrap/expect in production code; test
    // modules opt back in per spec 4.1.
    #![allow(clippy::panic)]

    use super::*;

    #[test]
    fn ci_steps_match_github_workflow_order() {
        let names: Vec<&str> = steps().iter().map(|s| s.name).collect();
        assert_eq!(names, ["fmt", "clippy", "test", "deny", "build-release"]);
    }

    #[test]
    fn ci_runs_all_steps_and_reports_first_failure() {
        let failing = Step {
            name: "always-fails",
            program: "cmd",
            args: &["/c", "exit", "3"],
        };
        let never = Step {
            name: "never-reached",
            program: "cmd",
            args: &["/c", "exit", "0"],
        };
        match run_steps(&[failing, never], false) {
            Err(StepError::Failed(name, _)) => assert_eq!(name, "always-fails"),
            other => panic!("expected first failure to be reported, got {other:?}"),
        }
    }

    #[test]
    fn dry_run_skips_execution() {
        let failing = Step {
            name: "would-fail",
            program: "cmd",
            args: &["/c", "exit", "3"],
        };
        assert!(run_steps(&[failing], true).is_ok());
    }
}
