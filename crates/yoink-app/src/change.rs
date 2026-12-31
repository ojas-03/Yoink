//! A new version takes the place of this one (phase 8, P5-R2). By then it is loaded and
//! known to be ours, the engine has stopped, and room and windows are given back.
//!
//! Windows lets nobody write over a program that runs, but it may get another name. So
//! this one steps aside as `yoink-app.old.exe`. The new one has to say that it is there.
//! If it does not, all of that is undone, and this one starts again.

use std::ffi::OsString;
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

/// The new version is started with this option.
pub const UPDATED: &str = "--updated";
/// This one is started with it again when the new one has failed.
pub const NOT_UPDATED: &str = "--not-updated";
/// What the new one says once its window is there.
const HERE: &str = "here";
/// How long it has for that.
const PATIENCE: Duration = Duration::from_secs(20);
/// How often it is looked at whether it still runs.
const CHECK: Duration = Duration::from_millis(100);
/// How often something is tried that a virus scanner may be in the way of.
const TRIES: u32 = 50;

/// Where a new version is put while it is loaded: beside the program `exe`.
pub fn new_beside(exe: &Path) -> PathBuf {
    exe.with_extension("new.exe")
}

fn old_beside(exe: &Path) -> PathBuf {
    exe.with_extension("old.exe")
}

/// Changes this program for the new one. This one has to end right after that. `args` are
/// the options it was started with.
pub fn change_over(args: &[OsString]) {
    let Ok(exe) = env::current_exe() else {
        return;
    };
    let start = |how: &str| {
        let mut program = Command::new(&exe);
        program.args(args).arg(how);
        program
    };
    if change(&exe, start(UPDATED), PATIENCE) {
        tracing::info!("the new version is there");
    } else if let Err(error) = start(NOT_UPDATED).spawn() {
        tracing::error!(%error, "this version cannot be started again");
    }
}

/// Puts the new version in the place of `exe`, and starts it with `start`. `false` if it
/// does not say within `patience` that it is there. Then everything is as before.
fn change(exe: &Path, mut start: Command, patience: Duration) -> bool {
    let (new, old) = (new_beside(exe), old_beside(exe));
    let _ = fs::remove_file(&old);
    if let Err(error) = insist(|| fs::rename(exe, &old)) {
        tracing::warn!(%error, "this version cannot step aside");
        return false;
    }
    start.stdin(Stdio::null()).stdout(Stdio::piped());
    let started = insist(|| fs::rename(&new, exe)).and_then(|()| start.spawn());
    let is_there = match started {
        Ok(new) => says_here(new, patience),
        Err(error) => {
            tracing::warn!(%error, "the new version cannot be started");
            false
        }
    };
    if !is_there {
        // It may not even have got that far.
        let _ = fs::rename(exe, &new);
        if let Err(error) = insist(|| fs::rename(&old, exe)) {
            tracing::error!(%error, "this version cannot get back to its place");
        }
        let _ = insist(|| fs::remove_file(&new));
    }
    is_there
}

/// Tries it for some seconds: others may look at the file just then.
fn insist(mut what: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let mut left = TRIES;
    loop {
        match what() {
            Err(error) if left > 0 && error.kind() == io::ErrorKind::PermissionDenied => {
                left -= 1;
                thread::sleep(CHECK);
            }
            done => return done,
        }
    }
}

/// Waits for the new one to say that it is there, and ends it if it does not.
fn says_here(mut new: Child, patience: Duration) -> bool {
    let (tell, told) = mpsc::channel();
    if let Some(output) = new.stdout.take() {
        thread::spawn(move || {
            let first = BufReader::new(output).lines().next();
            let _ = tell.send(matches!(first, Some(Ok(line)) if line.trim() == HERE));
        });
    }
    let since = Instant::now();
    let is_there = loop {
        // What it has started may hold on to its output. So the end of that is no sign.
        let is_over = since.elapsed() > patience || !matches!(new.try_wait(), Ok(None));
        match told.recv_timeout(CHECK) {
            Err(RecvTimeoutError::Timeout) if !is_over => {}
            said => break said == Ok(true),
        }
    };
    if !is_there {
        let _ = new.kill();
        let _ = new.wait();
    }
    is_there
}

/// The new version is there. The one before waits for that.
pub fn say_here() {
    let mut output = io::stdout();
    let _ = writeln!(output, "{HERE}").and_then(|()| output.flush());
}

/// Deletes the new version: the user has quit instead of restarting for it.
pub fn forget_the_new() {
    if let Ok(exe) = env::current_exe() {
        let _ = fs::remove_file(new_beside(&exe));
    }
}

/// Deletes the version before this one, once that has ended.
pub fn forget_the_old() {
    let Ok(old) = env::current_exe().map(|exe| old_beside(&exe)) else {
        return;
    };
    thread::spawn(move || {
        let _ = insist(|| fs::remove_file(&old));
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    const OLD: &[u8] = b"the old program";

    /// A folder with an old version that runs no more, and a new one.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let folder = format!("yoink-test-change-{name}-{}", std::process::id());
            let folder = env::temp_dir().join(folder);
            fs::create_dir_all(&folder).unwrap();
            let this = Self(folder);
            fs::write(this.exe(), OLD).unwrap();
            let shell = env::var_os("ComSpec").unwrap();
            fs::copy(shell, new_beside(&this.exe())).unwrap();
            this
        }

        fn exe(&self) -> PathBuf {
            self.0.join("yoink-app.exe")
        }

        /// Changes over to the new one, which does `what`.
        fn change(&self, what: &str, patience: u64) -> bool {
            let mut start = Command::new(self.exe());
            start.args(["/d", "/c", what]);
            change(&self.exe(), start, Duration::from_millis(patience))
        }

        fn files(&self) -> Vec<String> {
            let all = fs::read_dir(&self.0).unwrap();
            let mut all: Vec<_> = all
                .map(|file| file.unwrap().file_name().into_string().unwrap())
                .collect();
            all.sort_unstable();
            all
        }

        fn is_as_before(&self) -> bool {
            self.files() == ["yoink-app.exe"] && fs::read(self.exe()).unwrap() == OLD
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = insist(|| fs::remove_dir_all(&self.0));
        }
    }

    #[test]
    fn a_new_one_that_starts_stays() {
        let folder = Folder::new("good");
        // Something of the last time is no trouble.
        fs::write(old_beside(&folder.exe()), b"even older").unwrap();
        assert!(folder.change("echo here", 20_000));
        assert_eq!(folder.files(), ["yoink-app.exe", "yoink-app.old.exe"]);
        assert_eq!(fs::read(old_beside(&folder.exe())).unwrap(), OLD);
        assert!(fs::metadata(folder.exe()).unwrap().len() > 1_000);
    }

    #[test]
    fn a_new_one_that_does_not_start_is_undone() {
        for (name, what) in [("ends", "exit 1"), ("else", "echo hello")] {
            let folder = Folder::new(name);
            let since = Instant::now();
            assert!(!folder.change(what, 20_000), "{name}");
            // Nobody waits for one that is gone.
            assert!(since.elapsed() < Duration::from_secs(10), "{name}");
            assert!(folder.is_as_before(), "{name}: {:?}", folder.files());
        }
    }

    #[test]
    fn a_new_one_that_hangs_is_ended() {
        let folder = Folder::new("hangs");
        assert!(!folder.change("ping -n 30 127.0.0.1 >nul", 700));
        assert!(folder.is_as_before(), "{:?}", folder.files());
    }

    #[test]
    fn what_is_no_program_is_undone() {
        let folder = Folder::new("text");
        fs::write(new_beside(&folder.exe()), b"no program").unwrap();
        assert!(!folder.change("echo here", 20_000));
        assert!(folder.is_as_before(), "{:?}", folder.files());
        // Nor is anything lost when there is no new one at all.
        assert!(!folder.change("echo here", 20_000));
        assert!(folder.is_as_before(), "{:?}", folder.files());
    }
}
