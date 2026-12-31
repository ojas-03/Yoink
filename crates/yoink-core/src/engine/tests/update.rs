//! A newer version of Yoink: nothing happens before the user wants it, and nothing is put
//! in place that is not ours.

use yoink_testkit::{FakeKey, FakeReleases};

use super::*;
use crate::update::{UpdateError, UpdateState, Updates, signed_as};

const NEW: &[u8] = b"the new program";

/// A PC, the releases it asks, and the place for a new program.
struct Pc {
    device: Device,
    releases: FakeReleases,
    place: PathBuf,
}

/// One whose Yoink takes what `key` has signed.
fn pc(label: &str, key: &FakeKey, change: impl FnOnce(&mut Updates)) -> Pc {
    let (dir, clock) = (TestDir::new(label), Arc::new(FakeClock::new(NOW)));
    let releases = FakeReleases::default();
    let place = dir.app_paths().local_data_dir.join("yoink-app.new.exe");
    let mut updates = Updates {
        releases: Arc::new(releases.clone()),
        key: key.public(),
        place: Some(place.clone()),
        failed: false,
    };
    change(&mut updates);
    let device = Device::spawn_as(dir, clock, None, None, |config| {
        config.updates = Some(updates);
    });
    fs::create_dir_all(place.parent().unwrap()).unwrap();
    Pc {
        device,
        releases,
        place,
    }
}

fn version(text: &str) -> crate::update::Version {
    text.parse().unwrap()
}

impl Pc {
    /// What is known once nothing is under way any more.
    fn settled(&self, before: &UpdateState) -> UpdateState {
        let over = |s: &Snapshot| s.update != *before && !s.update.is_busy();
        self.device.wait(over).update.clone()
    }

    fn press(&self, command: Command) {
        self.device.send(command);
    }
}

#[test]
fn nothing_is_asked_before_the_button() {
    let key = FakeKey::default();
    let pc = pc("update-quiet", &key, |_| ());
    pc.releases
        .publish(NEW, key.sign(NEW, &signed_as(&version("99.0.0"))));
    // Nor does it load what nobody has shown yet.
    pc.press(Command::LoadUpdate);
    let_it_settle();
    assert_eq!(pc.device.snap().update, UpdateState::Unknown);
    assert_eq!(pc.releases.asked(), Vec::<String>::new());
}

#[test]
fn two_presses_put_the_new_one_in_its_place() {
    let key = FakeKey::default();
    let pc = pc("update-good", &key, |_| ());
    let new = version("99.0.0");
    pc.releases.publish(NEW, key.sign(NEW, &signed_as(&new)));
    pc.press(Command::LookForUpdate);
    let found = UpdateState::Found {
        version: new.clone(),
        can_load: true,
    };
    assert_eq!(pc.settled(&UpdateState::Unknown), found);
    assert!(!pc.place.exists());
    pc.press(Command::LoadUpdate);
    pc.press(Command::LoadUpdate);
    pc.device
        .wait(|s| s.update == UpdateState::Ready(new.clone()));
    assert_eq!(fs::read(&pc.place).unwrap(), NEW);
    // It is loaded once, however often somebody presses, and nothing else begins.
    pc.press(Command::LookForUpdate);
    let_it_settle();
    let asked = pc.releases.asked();
    let wanted = [
        "newest yoink-app.exe.minisig",
        "99.0.0 yoink-app.exe.minisig",
        "99.0.0 yoink-app.exe",
    ];
    assert_eq!(asked, wanted);
    assert_eq!(pc.device.snap().update, UpdateState::Ready(new));
}

#[test]
fn what_is_not_ours_is_refused() {
    let key = FakeKey::default();
    let pc = pc("update-wrong", &key, |_| ());
    let theirs = FakeKey::default().sign(NEW, &signed_as(&version("99.0.0")));
    pc.releases.publish(NEW, theirs);
    pc.press(Command::LookForUpdate);
    let found = pc.settled(&UpdateState::Unknown);
    pc.press(Command::LoadUpdate);
    let failed = UpdateState::Failed(UpdateError::NotOurs);
    assert_eq!(pc.settled(&found), failed);
    assert!(!pc.place.exists());
    // One can ask again.
    pc.releases.go_offline();
    pc.press(Command::LookForUpdate);
    let failed_again = UpdateState::Failed(UpdateError::Unreachable);
    assert_eq!(pc.settled(&failed), failed_again);
}

/// A copy in a folder that others can write to says that there is something newer, and
/// leaves it at that.
#[test]
fn a_copy_that_must_not_change_itself_only_looks() {
    let key = FakeKey::default();
    let pc = pc("update-trial", &key, |updates| updates.place = None);
    pc.releases
        .publish(NEW, key.sign(NEW, &signed_as(&version("99.0.0"))));
    pc.press(Command::LookForUpdate);
    let found = UpdateState::Found {
        version: version("99.0.0"),
        can_load: false,
    };
    assert_eq!(pc.settled(&UpdateState::Unknown), found);
    pc.press(Command::LoadUpdate);
    let_it_settle();
    assert_eq!(pc.device.snap().update, found);
    assert_eq!(pc.releases.asked().len(), 1);
}

#[test]
fn it_says_when_the_new_one_did_not_start() {
    let pc = pc("update-undone", &FakeKey::default(), |updates| {
        updates.failed = true;
    });
    let state = pc.device.snap().update.clone();
    assert_eq!(state, UpdateState::Failed(UpdateError::DidNotStart));
    pc.press(Command::LookForUpdate);
    assert_eq!(pc.settled(&state), UpdateState::Newest);
}
