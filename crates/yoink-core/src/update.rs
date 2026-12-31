//! New versions of Yoink: looking for one, loading it, and making sure that it is ours
//! (phase 8, P5-R2). Nothing here runs by itself; the user asks for it.
//!
//! A release has the program and a signature for it (minisign, Ed25519). That
//! also names the version, so nobody can pass off an old one with a known hole as new.
//! Before the program is there, what the signature says is only shown. What counts is
//! checked on exactly the bytes that are put in place.

use std::cmp::Ordering;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use minisign_verify::{PublicKey, Signature};
use yoink_platform::{GetError, Releases};

/// The public half of the key that releases are signed with. The other half never leaves
/// the owner's PC. Empty until he has made it: then no version updates itself.
pub const UPDATE_KEY: &str = include_str!("update.pub");
/// The program, as every release has it.
const PROGRAM: &str = "yoink-app.exe";
/// Its signature.
const SIGNATURE: &str = "yoink-app.exe.minisig";
/// What this program runs on, as the signature says it.
const KIND: &str = "windows-x64";
/// No signature is larger than this, and no program will be.
const SIGNATURE_LIMIT: u64 = 32 << 10;
const PROGRAM_LIMIT: u64 = 200 << 20;

/// A version such as 1.2.3 or 0.4.0-alpha.1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    numbers: [u64; 3],
    /// The word behind them and its number. A version with one comes before the same
    /// version without.
    word: Option<(String, u64)>,
}

impl Version {
    /// The one that runs.
    pub fn this() -> Self {
        let this = env!("CARGO_PKG_VERSION").parse();
        this.unwrap_or(Self {
            numbers: [0; 3],
            word: None,
        })
    }
}

impl FromStr for Version {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        let number = |text: &str| {
            let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| text.parse().ok()).flatten().ok_or(())
        };
        let (plain, word) = match text.split_once('-') {
            None => (text, None),
            Some((plain, word)) => {
                let (word, count) = word.split_once('.').ok_or(())?;
                let letters = !word.is_empty() && word.bytes().all(|b| b.is_ascii_lowercase());
                let word = letters.then(|| word.to_owned()).ok_or(())?;
                (plain, Some((word, number(count)?)))
            }
        };
        let mut parts = plain.split('.').map(number);
        let mut next = || parts.next().unwrap_or(Err(()));
        let numbers = [next()?, next()?, next()?];
        let over = parts.next().is_none();
        over.then_some(Self { numbers, word }).ok_or(())
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.numbers;
        write!(f, "{major}.{minor}.{patch}")?;
        match &self.word {
            Some((word, count)) => write!(f, "-{word}.{count}"),
            None => Ok(()),
        }
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let words = || match (&self.word, &other.word) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(ours), Some(theirs)) => ours.cmp(theirs),
        };
        self.numbers.cmp(&other.numbers).then_with(words)
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Where an engine gets new versions from.
#[derive(Clone)]
pub struct Updates {
    /// The releases.
    pub releases: Arc<dyn Releases>,
    /// The public key they are signed with, as minisign writes it.
    pub key: String,
    /// Where the new program is put. `None` for a copy that must not change itself:
    /// others could put something else there.
    pub place: Option<PathBuf>,
    /// This one had already been changed for a newer one, which did not start.
    pub failed: bool,
}

/// What is known about a newer version.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateState {
    /// Nobody has asked yet.
    #[default]
    Unknown,
    /// Asking.
    Looking,
    /// There is none.
    Newest,
    /// There is one.
    Found {
        /// This one.
        version: Version,
        /// This copy can change itself for it.
        can_load: bool,
    },
    /// It is on its way.
    Loading {
        /// This one.
        version: Version,
        /// So much of it is there.
        percent: u8,
    },
    /// It is there, and ours. Yoink has to start anew for it.
    Ready(Version),
    /// It did not work.
    Failed(UpdateError),
}

impl UpdateState {
    /// Something is under way, so nothing else begins.
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Looking | Self::Loading { .. } | Self::Ready(_))
    }
}

/// Why there is no update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateError {
    /// No internet, or no answer.
    Unreachable,
    /// What came is not what we have signed.
    NotOurs,
    /// It cannot be put on the disk.
    NotSaved,
    /// The new version did not start, so the old one is back.
    DidNotStart,
}

impl From<GetError> for UpdateError {
    fn from(why: GetError) -> Self {
        match why {
            GetError::Unreachable => Self::Unreachable,
            GetError::Missing | GetError::TooLarge => Self::NotOurs,
        }
    }
}

/// The signature of a release, and what it says.
fn signature(
    releases: &dyn Releases,
    of: Option<&Version>,
) -> Result<Option<(Signature, Version)>, UpdateError> {
    let of = of.map(Version::to_string);
    let text = match releases.get(of.as_deref(), SIGNATURE, SIGNATURE_LIMIT, &mut |_, _| {
        ControlFlow::Continue(())
    }) {
        Err(GetError::Missing) => return Ok(None),
        text => text?,
    };
    let text = std::str::from_utf8(&text).map_err(|_| UpdateError::NotOurs)?;
    let signature = Signature::decode(text).map_err(|_| UpdateError::NotOurs)?;
    let version = says(signature.trusted_comment()).ok_or(UpdateError::NotOurs)?;
    Ok(Some((signature, version)))
}

/// The version in "yoink 1.2.3 windows-x64".
fn says(comment: &str) -> Option<Version> {
    let version = comment.strip_prefix("yoink ")?.strip_suffix(KIND)?;
    version.strip_suffix(' ')?.parse().ok()
}

/// What the owner's signature says about a program of this version.
pub fn signed_as(version: &Version) -> String {
    format!("yoink {version} {KIND}")
}

/// Whether there is a version newer than `now`.
pub fn look(releases: &dyn Releases, now: &Version) -> Result<Option<Version>, UpdateError> {
    let newest = signature(releases, None)?.map(|(_, version)| version);
    Ok(newest.filter(|newest| newest > now))
}

/// Loads `version` and puts it at `to`, once it is certain that it is ours. `progress`
/// hears how much of it is there, from 0 to 1, and may end it.
pub fn load(
    releases: &dyn Releases,
    key: &str,
    version: &Version,
    to: &Path,
    progress: &mut dyn FnMut(f32) -> ControlFlow<()>,
) -> Result<(), UpdateError> {
    let key = PublicKey::decode(key.trim()).map_err(|_| UpdateError::NotOurs)?;
    let (signature, says) = signature(releases, Some(version))?.ok_or(UpdateError::NotOurs)?;
    if says != *version {
        return Err(UpdateError::NotOurs);
    }
    let part = &mut |done: u64, all: Option<u64>| {
        let all = all.filter(|all| *all > 0);
        progress(all.map_or(0.0, |all| (done as f64 / all as f64).min(1.0) as f32))
    };
    let of = version.to_string();
    let program = releases.get(Some(&of), PROGRAM, PROGRAM_LIMIT, part)?;
    // That also proves what the signature says: the version is part of what is signed.
    key.verify(&program, &signature, false)
        .map_err(|_| UpdateError::NotOurs)?;
    save(&program, to).map_err(|error| {
        tracing::warn!(%error, "the new version cannot be saved");
        let _ = fs::remove_file(to);
        UpdateError::NotSaved
    })
}

/// All of it is on the disk before anybody relies on that.
fn save(program: &[u8], to: &Path) -> io::Result<()> {
    let mut file = File::create(to)?;
    file.write_all(program)?;
    file.sync_all()
}

#[cfg(test)]
mod tests;
