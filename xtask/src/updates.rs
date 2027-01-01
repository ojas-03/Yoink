//! The owner's part of updates (phase 8, P5-R2): `xtask key` makes the key that programs
//! are signed with, once, and `xtask sign` signs the program of a draft release with it.
//!
//! The secret half never leaves his PC, and is encrypted with a passphrase that only he
//! knows. Nothing here takes that from an option or a variable, and nothing shows it.

use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::process::Command;

use minisign::{KeyAlgorithm, KeyPair, PublicKeyBox, SecretKeyBox};

use crate::release::{EXE, SUMS, sums_line};

/// The public half, as the app has it built in.
pub const PUBLIC: &str = "crates/yoink-core/src/update.pub";
/// Where the secret half goes in the user's folder, unless he says something else.
const SECRET: &str = r"Yoink-Key\yoink-update.key";

/// Why there is no key or no signature.
#[derive(Debug, thiserror::Error)]
pub enum UpdatesError {
    /// The options are wrong.
    #[error(
        "usage: cargo xtask key [--file PATH]\n       cargo xtask sign --version X.Y.Z [--file PATH]"
    )]
    Usage,
    /// Whoever loses the key can never update the programs that are out there.
    #[error("{} is there already. It is not replaced: every Yoink out there trusts that key", .0.display())]
    ThereAlready(PathBuf),
    /// It would be pushed with everything else some day.
    #[error("{} is in the repository. The key must be somewhere else", .0.display())]
    InRepository(PathBuf),
    /// `gh` is missing or reported a failure.
    #[error("gh: {0}")]
    GitHub(String),
    /// What GitHub has is not what it has built.
    #[error("{EXE} is not the program in {SUMS}. Nothing was signed")]
    OtherProgram,
    /// minisign refused, for instance the passphrase.
    #[error("{0}")]
    Minisign(#[from] minisign::PError),
    /// Reading or writing failed.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file or directory involved.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
}

type Result<T> = std::result::Result<T, UpdatesError>;

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> UpdatesError + '_ {
    move |source| UpdatesError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// The options, in any order: the version if it is wanted, and the file with the secret
/// half.
fn options(args: impl IntoIterator<Item = String>) -> Result<(Option<String>, PathBuf)> {
    let (mut version, mut file) = (None, None);
    let mut args = args.into_iter();
    while let Some(option) = args.next() {
        let value = args.next().ok_or(UpdatesError::Usage)?;
        match option.as_str() {
            "--version" => version = Some(value),
            "--file" => file = Some(PathBuf::from(value)),
            _ => return Err(UpdatesError::Usage),
        }
    }
    let home = || std::env::var_os("USERPROFILE").map(|home| Path::new(&home).join(SECRET));
    let file = file.or_else(home).ok_or(UpdatesError::Usage)?;
    Ok((version, file))
}

/// `cargo xtask key`.
pub fn run_key(args: impl IntoIterator<Item = String>, root: &Path) -> Result<()> {
    let (None, file) = options(args)? else {
        return Err(UpdatesError::Usage);
    };
    may_be_made(&file, root)?;
    println!("Think of a passphrase, and write it down where only you find it.");
    println!("Without it nobody can ever sign an update again.\n");
    make_key(&file, &root.join(PUBLIC), None)?;
    println!("\nThe secret half is in {}", file.display());
    println!("Keep a copy of that file in another place. The public half is in {PUBLIC}.");
    Ok(())
}

/// Nothing is overwritten, and nothing secret comes into the repository.
fn may_be_made(file: &Path, root: &Path) -> Result<()> {
    let public = root.join(PUBLIC);
    let has_one = std::fs::read_to_string(&public).is_ok_and(|key| !key.trim().is_empty());
    for there in [(file.exists(), file), (has_one, public.as_path())] {
        if let (true, path) = there {
            return Err(UpdatesError::ThereAlready(path.to_path_buf()));
        }
    }
    let file = std::path::absolute(file).map_err(io_at(file))?;
    let root = std::path::absolute(root).map_err(io_at(root))?;
    if file.starts_with(root) {
        return Err(UpdatesError::InRepository(file));
    }
    Ok(())
}

/// Without `passphrase` minisign asks for it, twice.
fn make_key(secret: &Path, public: &Path, passphrase: Option<String>) -> Result<()> {
    let pair = KeyPair::generate_encrypted_keypair(KeyAlgorithm::Ed25519, passphrase)?;
    if let Some(folder) = secret.parent() {
        std::fs::create_dir_all(folder).map_err(io_at(folder))?;
    }
    let comment = Some("Yoink updates, secret key");
    std::fs::write(secret, pair.sk.to_box(comment)?.to_bytes()).map_err(io_at(secret))?;
    std::fs::write(public, pair.pk.to_box()?.to_bytes()).map_err(io_at(public))
}

/// `cargo xtask sign`: the program comes from the draft that GitHub has built, and its
/// signature goes back there.
pub fn run_sign(args: impl IntoIterator<Item = String>, root: &Path) -> Result<()> {
    let (Some(version), file) = options(args)? else {
        return Err(UpdatesError::Usage);
    };
    let tag = format!("v{version}");
    let folder = root.join("target").join("sign");
    std::fs::create_dir_all(&folder).map_err(io_at(&folder))?;
    println!("=== loading {EXE} of the draft {tag}");
    let there = folder.display().to_string();
    let wanted = ["--pattern", EXE, "--pattern", SUMS, "--dir", &there];
    gh(&[&["release", "download", &tag, "--clobber"][..], &wanted].concat())?;
    let read = |name: &str| {
        let path = folder.join(name);
        std::fs::read(&path).map_err(io_at(&path))
    };
    let (program, sums) = (read(EXE)?, read(SUMS)?);
    if !is_in_sums(&program, &String::from_utf8_lossy(&sums)) {
        return Err(UpdatesError::OtherProgram);
    }
    println!("=== signing it with {}", file.display());
    let public = root.join(PUBLIC);
    let signature = sign(&program, &version, &file, &public, None)?;
    let path = folder.join(format!("{EXE}.minisig"));
    std::fs::write(&path, signature).map_err(io_at(&path))?;
    let path = path.display().to_string();
    gh(&["release", "upload", &tag, &path, "--clobber"])?;
    println!("=== signed. Once the draft is published, every installed Yoink finds it");
    Ok(())
}

fn gh(args: &[&str]) -> Result<()> {
    // With more than one remote `gh` cannot know which one is meant and asks for a
    // default that a fresh clone does not have; the origin of this one is always it.
    let mut all: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    if let Some(repo) = origin_repo() {
        all.push("--repo".to_owned());
        all.push(repo);
    }
    let status = Command::new("gh").args(&all).status();
    let status = status.map_err(|error| UpdatesError::GitHub(error.to_string()))?;
    if status.success() {
        Ok(())
    } else {
        Err(UpdatesError::GitHub(status.to_string()))
    }
}

/// The `owner/name` of the origin remote, for `gh --repo`. `None` when it is not a
/// GitHub address that can be read, and then `gh` uses its own default.
fn origin_repo() -> Option<String> {
    let out = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    let url = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let after = url
        .split("github.com")
        .nth(1)?
        .trim_start_matches([':', '/']);
    let repo = after.trim_end_matches(".git");
    (!repo.is_empty()).then(|| repo.to_owned())
}

fn is_in_sums(program: &[u8], sums: &str) -> bool {
    let line = sums_line(program, EXE);
    sums.lines().any(|other| other == line.trim_end())
}

/// The signature for `program`, which also says its version. It is only given out if the
/// app will take it. Without `passphrase` minisign asks for it.
fn sign(
    program: &[u8],
    version: &str,
    secret: &Path,
    public: &Path,
    passphrase: Option<String>,
) -> Result<String> {
    let text = |path: &Path| std::fs::read_to_string(path).map_err(io_at(path));
    let public = PublicKeyBox::from_string(&text(public)?)?.into_public_key()?;
    let secret = SecretKeyBox::from_string(&text(secret)?)?.into_secret_key(passphrase)?;
    // As `yoink_core::update` reads it.
    let says = format!("yoink {version} windows-x64");
    let name = Some("Yoink, signature for updates");
    let signature = minisign::sign(Some(&public), &secret, program, Some(&says), name)?;
    minisign::verify(
        &public,
        &signature,
        Cursor::new(program),
        true,
        false,
        false,
    )?;
    Ok(signature.into_string())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]

    use std::ops::ControlFlow;

    use yoink_core::update::{Version, load, look};
    use yoink_testkit::FakeReleases;

    use super::*;

    /// A repository and a place for the key, both only for the test.
    fn folder(name: &str) -> PathBuf {
        let folder = format!("yoink-xtask-{name}-{}", std::process::id());
        let folder = std::env::temp_dir().join(folder);
        let _ = std::fs::remove_dir_all(&folder);
        let public = folder.join("repository").join(PUBLIC);
        std::fs::create_dir_all(public.parent().unwrap()).unwrap();
        std::fs::write(public, "").unwrap();
        folder
    }

    /// What this signs, the app takes; and nothing else.
    #[test]
    fn the_app_takes_what_is_signed_here() {
        let folder = folder("sign");
        let (secret, root) = (folder.join("key").join("it.key"), folder.join("repository"));
        let public = root.join(PUBLIC);
        let passphrase = || Some("correct horse".to_owned());
        may_be_made(&secret, &root).unwrap();
        make_key(&secret, &public, passphrase()).unwrap();
        let signature = sign(b"new", "9.0.0", &secret, &public, passphrase()).unwrap();
        let releases = FakeReleases::default();
        releases.publish(b"new", signature);
        let new: Version = "9.0.0".parse().unwrap();
        assert_eq!(look(&releases, &Version::this()), Ok(Some(new.clone())));
        let key = std::fs::read_to_string(&public).unwrap();
        let (to, go_on) = (folder.join("new.exe"), &mut |_| ControlFlow::Continue(()));
        assert_eq!(load(&releases, &key, &new, &to, go_on), Ok(()));
        // The secret half is no use without the passphrase.
        let wrong = sign(b"new", "9.0.0", &secret, &public, Some("wrong".to_owned()));
        assert!(matches!(wrong, Err(UpdatesError::Minisign(_))));
        assert!(
            !std::fs::read_to_string(&secret)
                .unwrap()
                .contains("correct horse")
        );
        // There is one key, for good.
        let again = may_be_made(&folder.join("other.key"), &root);
        assert!(matches!(again, Err(UpdatesError::ThereAlready(_))));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_key_never_comes_into_the_repository() {
        let folder = folder("place");
        let root = folder.join("repository");
        let inside = may_be_made(&root.join("target").join("it.key"), &root);
        assert!(matches!(inside, Err(UpdatesError::InRepository(_))));
        std::fs::write(folder.join("it.key"), "one").unwrap();
        let there = may_be_made(&folder.join("it.key"), &root);
        assert!(matches!(there, Err(UpdatesError::ThereAlready(_))));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn only_the_program_that_github_has_built_is_signed() {
        let sums = format!(
            "{}{}",
            sums_line(b"setup", "Yoink-Setup.exe"),
            sums_line(b"app", EXE)
        );
        assert!(is_in_sums(b"app", &sums));
        assert!(!is_in_sums(b"another", &sums));
        assert!(!is_in_sums(b"setup", &sums));
    }

    #[test]
    fn the_options_may_come_in_any_order() {
        let options = |list: &[&str]| options(list.iter().map(|s| s.to_string()));
        let (version, file) = options(&["--file", r"D:\it.key", "--version", "1.0.0"]).unwrap();
        assert_eq!(
            (version.as_deref(), file),
            (Some("1.0.0"), PathBuf::from(r"D:\it.key"))
        );
        for bad in [&["--version"][..], &["--passphrase", "x"], &["1.0.0"]] {
            assert!(options(bad).is_err(), "{bad:?}");
        }
    }
}
