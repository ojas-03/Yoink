#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::Mutex;

use minisign::{KeyAlgorithm, KeyPair};

use super::*;

/// What the signature says of the version that is offered here.
const RIGHT: &str = "yoink 1.1.0 windows-x64";

/// A key as the owner has one.
fn key() -> KeyPair {
    KeyPair::generate_unencrypted_keypair(KeyAlgorithm::Ed25519).unwrap()
}

fn public(key: &KeyPair) -> String {
    key.pk.to_box().unwrap().into_string()
}

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

/// A server with one release, and what it was asked for.
#[derive(Default)]
struct Server {
    signature: Option<String>,
    program: Vec<u8>,
    gone: bool,
    asked: Mutex<Vec<String>>,
}

impl Server {
    /// `program`, signed by `key` with this comment.
    fn with(key: &KeyPair, program: &[u8], comment: &str) -> Self {
        let signature = minisign::sign(None, &key.sk, program, Some(comment), None);
        Self {
            signature: Some(signature.unwrap().into_string()),
            program: program.to_vec(),
            ..Self::default()
        }
    }
}

impl Releases for Server {
    fn get(
        &self,
        of: Option<&str>,
        name: &str,
        limit: u64,
        progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<Vec<u8>, GetError> {
        let of = of.unwrap_or("newest");
        self.asked.lock().unwrap().push(format!("{of} {name}"));
        if self.gone {
            return Err(GetError::Unreachable);
        }
        let file = match name {
            SIGNATURE => self
                .signature
                .clone()
                .ok_or(GetError::Missing)?
                .into_bytes(),
            PROGRAM => self.program.clone(),
            name => panic!("{name}"),
        };
        let all = file.len() as u64;
        if all > limit {
            return Err(GetError::TooLarge);
        }
        progress(all / 4, Some(all));
        progress(all, Some(all));
        Ok(file)
    }
}

/// A file that is not there yet, in a folder of its own.
struct Place(PathBuf);

impl Place {
    fn new(name: &str) -> Self {
        let folder = format!("yoink-test-update-{name}-{}", std::process::id());
        let folder = std::env::temp_dir().join(folder);
        fs::create_dir_all(&folder).unwrap();
        Self(folder.join("yoink-app.new.exe"))
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0.parent().unwrap());
    }
}

#[test]
fn versions_have_an_order() {
    let all = [
        "0.4.0-alpha.1",
        "0.4.0-alpha.2",
        "0.4.0-alpha.10",
        "0.4.0-beta.1",
        "0.4.0",
        "0.4.1",
        "0.10.0",
        "1.0.0",
    ];
    for pair in all.windows(2) {
        assert!(version(pair[0]) < version(pair[1]), "{pair:?}");
    }
    for text in all {
        assert_eq!(version(text).to_string(), text);
    }
    let none = [
        "",
        "1",
        "1.2",
        "1.2.3.4",
        "1.2.x",
        "1.2.3-",
        "1.2.3-alpha",
        "1.2.3-Alpha.1",
        "+1.2.3",
        "1.2.3 ",
        "1..3",
        "99999999999999999999.0.0",
    ];
    for bad in none {
        assert_eq!(bad.parse::<Version>(), Err(()), "{bad:?}");
    }
    assert_eq!(Version::this().to_string(), env!("CARGO_PKG_VERSION"));
}

#[test]
fn only_a_newer_version_is_an_update() {
    let server = Server::with(&key(), b"new", RIGHT);
    let looked = |now: &str| look(&server, &version(now)).unwrap();
    assert_eq!(looked("1.0.0"), Some(version("1.1.0")));
    assert_eq!(looked("1.1.0-alpha.3"), Some(version("1.1.0")));
    assert_eq!(looked("1.1.0"), None);
    assert_eq!(looked("1.2.0"), None);
    // Looking only asks for the few bytes that say it.
    let asked = server.asked.lock().unwrap();
    let few = |asked: &String| asked == "newest yoink-app.exe.minisig";
    assert!(asked.iter().all(few));
}

/// Without a release there is nothing newer. Without internet nobody knows.
#[test]
fn no_release_is_no_update() {
    let mut server = Server::default();
    assert_eq!(look(&server, &version("1.0.0")), Ok(None));
    server.gone = true;
    let none = look(&server, &version("1.0.0"));
    assert_eq!(none, Err(UpdateError::Unreachable));
}

#[test]
fn what_we_have_signed_is_put_in_its_place() {
    let (key, place) = (key(), Place::new("good"));
    let server = Server::with(&key, b"the new program", RIGHT);
    let mut heard = Vec::new();
    let mut hear = |part| heard.push(part);
    let done = load(
        &server,
        &public(&key),
        &version("1.1.0"),
        &place.0,
        &mut hear,
    );
    assert_eq!(done, Ok(()));
    assert_eq!(fs::read(&place.0).unwrap(), b"the new program");
    assert_eq!(heard.last(), Some(&1.0));
    assert!(heard[0] < 0.3);
    // Exactly the version that was shown, even if there is a newer one by now.
    let asked = server.asked.lock().unwrap();
    assert!(asked.iter().all(|asked| asked.starts_with("1.1.0 ")));
}

/// Nothing is written unless all of it is right.
#[test]
fn a_wrong_signature_changes_nothing() {
    let (ours, theirs, place) = (key(), key(), Place::new("wrong"));
    let refused = |server: Server, key: &str| {
        let done = load(&server, key, &version("1.1.0"), &place.0, &mut |_| ());
        assert_eq!(done, Err(UpdateError::NotOurs));
        assert!(!place.0.exists());
    };
    let key = public(&ours);
    refused(Server::with(&theirs, b"evil", RIGHT), &key);
    // Another program than the one that was signed, and half of one.
    let mut other = Server::with(&ours, b"the new program", RIGHT);
    other.program = b"the new progrom".to_vec();
    refused(other, &key);
    let mut half = Server::with(&ours, b"the new program", RIGHT);
    half.program.truncate(7);
    refused(half, &key);
    // An old version that is offered as the new one, as it is and with a changed text.
    let old = || Server::with(&ours, b"old", "yoink 1.0.0 windows-x64");
    refused(old(), &key);
    let mut old = old();
    old.signature = old.signature.map(|text| text.replace("1.0.0", "1.1.0"));
    refused(old, &key);
    // Something else that we have signed.
    for comment in ["yoink 1.1.0 linux-x64", "timestamp:1798727590"] {
        refused(Server::with(&ours, b"new", comment), &key);
    }
    // One that has no key yet takes nothing.
    refused(Server::with(&ours, b"new", RIGHT), "");
}

#[test]
fn nothing_is_loaded_without_an_end() {
    struct Endless;
    impl Releases for Endless {
        fn get(
            &self,
            _: Option<&str>,
            _: &str,
            limit: u64,
            _: &mut dyn FnMut(u64, Option<u64>),
        ) -> Result<Vec<u8>, GetError> {
            assert!(limit <= 200 << 20);
            Err(GetError::TooLarge)
        }
    }
    let none = look(&Endless, &version("1.0.0"));
    assert_eq!(none, Err(UpdateError::NotOurs));
}

#[test]
fn a_disk_that_takes_nothing_is_said() {
    let (key, place) = (key(), Place::new("disk"));
    let server = Server::with(&key, b"new", RIGHT);
    fs::create_dir(&place.0).unwrap();
    let new = version("1.1.0");
    let done = load(&server, &public(&key), &new, &place.0, &mut |_| ());
    assert_eq!(done, Err(UpdateError::NotSaved));
}

/// The key in the program is one, or there is none yet.
#[test]
fn the_key_can_be_read() {
    let key = UPDATE_KEY.trim();
    assert!(key.is_empty() || PublicKey::decode(key).is_ok());
}
