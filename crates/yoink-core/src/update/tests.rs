#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use yoink_testkit::{FakeKey, FakeReleases};

use super::*;

/// What the signature says of the version that is offered here.
const RIGHT: &str = "yoink 1.1.0 windows-x64";

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

/// A server whose newest release is `program`, signed by `key` with this comment.
fn server(key: &FakeKey, program: &[u8], comment: &str) -> FakeReleases {
    let releases = FakeReleases::default();
    releases.publish(program, key.sign(program, comment));
    releases
}

/// Loads 1.1.0 without looking at how far it is.
fn load_it(releases: &dyn Releases, key: &str, place: &Place) -> Result<(), UpdateError> {
    let go_on = &mut |_| ControlFlow::Continue(());
    load(releases, key, &version("1.1.0"), &place.0, go_on)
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
    let server = server(&FakeKey::default(), b"new", RIGHT);
    let looked = |now: &str| look(&server, &version(now)).unwrap();
    assert_eq!(looked("1.0.0"), Some(version("1.1.0")));
    assert_eq!(looked("1.1.0-alpha.3"), Some(version("1.1.0")));
    assert_eq!(looked("1.1.0"), None);
    assert_eq!(looked("1.2.0"), None);
    // Looking only asks for the few bytes that say it.
    assert_eq!(server.asked(), ["newest yoink-app.exe.minisig"; 4]);
}

/// Without a release there is nothing newer. Without internet nobody knows.
#[test]
fn no_release_is_no_update() {
    let server = FakeReleases::default();
    assert_eq!(look(&server, &version("1.0.0")), Ok(None));
    server.go_offline();
    let none = look(&server, &version("1.0.0"));
    assert_eq!(none, Err(UpdateError::Unreachable));
}

#[test]
fn what_we_have_signed_is_put_in_its_place() {
    let (key, place) = (FakeKey::default(), Place::new("good"));
    let server = server(&key, b"the new program", RIGHT);
    let mut heard = Vec::new();
    let hear = &mut |part| {
        heard.push(part);
        ControlFlow::Continue(())
    };
    let new = version("1.1.0");
    let done = load(&server, &key.public(), &new, &place.0, hear);
    assert_eq!(done, Ok(()));
    assert_eq!(fs::read(&place.0).unwrap(), b"the new program");
    assert_eq!(heard.last(), Some(&1.0));
    assert!(heard[0] < 0.3);
    // Exactly the version that was shown, even if there is a newer one by now.
    let asked = server.asked();
    assert!(asked.iter().all(|asked| asked.starts_with("1.1.0 ")));
}

/// Nothing is written unless all of it is right.
#[test]
fn a_wrong_signature_changes_nothing() {
    let (ours, place) = (FakeKey::default(), Place::new("wrong"));
    let refused = |server: FakeReleases, key: &str| {
        assert_eq!(load_it(&server, key, &place), Err(UpdateError::NotOurs));
        assert!(!place.0.exists());
    };
    let key = ours.public();
    refused(server(&FakeKey::default(), b"evil", RIGHT), &key);
    // Another program than the one that was signed, and half of one.
    for program in [&b"the new progrom"[..], b"the new"] {
        let server = FakeReleases::default();
        server.publish(program, ours.sign(b"the new program", RIGHT));
        refused(server, &key);
    }
    // An old version that is offered as the new one, as it is and with a changed text.
    let old = "yoink 1.0.0 windows-x64";
    refused(server(&ours, b"old", old), &key);
    let renamed = FakeReleases::default();
    renamed.publish(b"old", ours.sign(b"old", old).replace("1.0.0", "1.1.0"));
    refused(renamed, &key);
    // Something else that we have signed.
    for comment in ["yoink 1.1.0 linux-x64", "timestamp:1798727590"] {
        refused(server(&ours, b"new", comment), &key);
    }
    // One that has no key yet takes nothing.
    refused(server(&ours, b"new", RIGHT), "");
}

/// Whoever quits does not wait for the rest.
#[test]
fn loading_ends_when_nobody_wants_it_any_more() {
    let (key, place) = (FakeKey::default(), Place::new("ended"));
    let server = server(&key, b"new", RIGHT);
    let stop = &mut |_| ControlFlow::Break(());
    let done = load(&server, &key.public(), &version("1.1.0"), &place.0, stop);
    assert_eq!(done, Err(UpdateError::Unreachable));
    assert!(!place.0.exists());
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
            _: &mut dyn FnMut(u64, Option<u64>) -> ControlFlow<()>,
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
    let (key, place) = (FakeKey::default(), Place::new("disk"));
    let server = server(&key, b"new", RIGHT);
    fs::create_dir(&place.0).unwrap();
    let done = load_it(&server, &key.public(), &place);
    assert_eq!(done, Err(UpdateError::NotSaved));
}

/// The key in the program is one, or there is none yet.
#[test]
fn the_key_can_be_read() {
    let key = UPDATE_KEY.trim();
    assert!(key.is_empty() || PublicKey::decode(key).is_ok());
}
