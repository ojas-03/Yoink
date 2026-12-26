//! Real files, a real connection, both ends in this process.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicUsize};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use yoink_net::identity::DeviceIdentity;
use yoink_net::{AcceptedChannel, Alpn, PeerConnection, PinSet, TransportEndpoint, TransportError};
use yoink_platform::{FoundFile, FoundFiles, OwnRights, UserRights, file_time};
use yoink_proto::{
    Capabilities, FILE_BLOCK_BYTES, FileTrouble, Hello, ProtocolVersion, TransferMessage,
    WireDeviceInfo,
};
use yoink_testkit::FakeClock;

use super::*;

const COPY: u64 = 0xC0B7;

/// A folder of its own for one test, removed afterwards.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("yoink-transfer-{}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, path: &str, bytes: &[u8]) -> FoundFile {
        let source = self.0.join(path);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, bytes).unwrap();
        self.found(path)
    }

    /// `size` zeros, without writing them.
    fn large(&self, path: &str, size: u64) -> FoundFile {
        let file = fs::File::create(self.0.join(path)).unwrap();
        file.set_len(size).unwrap();
        drop(file);
        self.found(path)
    }

    fn folder(&self, path: &str) -> FoundFile {
        fs::create_dir_all(self.0.join(path)).unwrap();
        self.found(path)
    }

    fn found(&self, path: &str) -> FoundFile {
        let source = self.0.join(path);
        let meta = fs::metadata(&source).unwrap();
        FoundFile {
            path: path.to_owned(),
            source,
            size: if meta.is_dir() { 0 } else { meta.len() },
            modified: file_time(&meta),
            dir: meta.is_dir(),
            zone: 0,
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Contents that differ everywhere.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let step = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as u8
    };
    std::iter::repeat_with(step).take(len).collect()
}

/// Both ends of a new connection from `b` to `a`.
pub(crate) async fn connect(a: &Pc, b: &Pc) -> (PeerConnection, PeerConnection) {
    let to = a.end.local_addr().unwrap();
    let fp = a.hello.device.cert_fp;
    let (here, away) = tokio::join!(b.end.dial(to, Alpn::Yoink, Some(fp)), a.end.accept());
    (away.unwrap().unwrap(), here.unwrap())
}

pub(crate) struct Pc {
    end: TransportEndpoint,
    pub(crate) pins: PinSet,
    pub(crate) hello: Hello,
}

impl Pc {
    pub(crate) fn new() -> Self {
        let id = DeviceIdentity::generate(&FakeClock::new(1_700_000_000)).unwrap();
        let pins = PinSet::new();
        let end = TransportEndpoint::bind("127.0.0.1:0".parse().unwrap(), &id, pins.clone());
        Self {
            end: end.unwrap(),
            pins,
            hello: Hello {
                version: ProtocolVersion::V1,
                capabilities: Capabilities::FILES,
                device: WireDeviceInfo {
                    id: id.device_id(),
                    cert_fp: id.cert_fingerprint(),
                    name: "PC".to_owned(),
                },
            },
        }
    }
}

/// Two connected PCs. The first one offers files as [`COPY`].
struct Link {
    away: PeerConnection,
    here: PeerConnection,
    hello: Hello,
    /// The connection that pastes use, the last one made.
    current: Arc<Mutex<PeerConnection>>,
    /// Nobody waits for a broken connection to come back.
    gives_up: bool,
    files: Arc<OfferedFiles>,
    /// The transfers as the PC with the files sees them.
    sending: Log,
    ends: (Pc, Pc),
}

impl Link {
    async fn new(files: Vec<FoundFile>) -> Self {
        Self::with_rights(files, Arc::new(OwnRights)).await
    }

    async fn with_rights(files: Vec<FoundFile>, rights: Arc<dyn UserRights>) -> Self {
        let (a, b) = (Pc::new(), Pc::new());
        a.pins.insert(b.hello.device.cert_fp);
        b.pins.insert(a.hello.device.cert_fp);
        let (away, here) = connect(&a, &b).await;
        let found = FoundFiles {
            files,
            ..FoundFiles::default()
        };
        let link = Self {
            away,
            here: here.clone(),
            hello: b.hello.clone(),
            current: Arc::new(Mutex::new(here)),
            gives_up: false,
            files: Arc::new(OfferedFiles::new(found, rights)),
            sending: Log::default(),
            ends: (a, b),
        };
        link.answer();
        link
    }

    /// Connects them once more.
    async fn again(&mut self) {
        (self.away, self.here) = connect(&self.ends.0, &self.ends.1).await;
        *self.current.lock().unwrap() = self.here.clone();
        self.answer();
    }

    /// The first PC serves what is asked for on its connection.
    fn answer(&self) {
        let (conn, hello) = (self.away.clone(), self.ends.0.hello.clone());
        let (files, log) = (Arc::clone(&self.files), Arc::clone(&self.sending));
        tokio::spawn(async move {
            while let Ok(AcceptedChannel::Transfer(mut tx, mut rx, _)) =
                conn.accept_any_channel(&hello).await
            {
                let (files, log) = (Arc::clone(&files), Arc::clone(&log));
                tokio::spawn(async move {
                    if opened(&mut rx).await != Some(COPY) {
                        let _ = tx.send(&TransferMessage::Gone).await;
                        return;
                    }
                    let transfer = Arc::new(Transfer::default());
                    log.lock().unwrap().push(Arc::clone(&transfer));
                    serve(files, tx, rx, transfer).await;
                });
            }
        });
    }

    /// The copy as the PC sees it that pastes, and the transfers it starts.
    async fn files(&self, copy: u64) -> Result<(Arc<RemoteFiles>, Log), TransferEnd> {
        let manifest = fetch_list(&self.here, &self.hello, copy).await?;
        let (current, hello, log) = (
            Arc::clone(&self.current),
            self.hello.clone(),
            Log::default(),
        );
        let (runtime, pastes) = (tokio::runtime::Handle::current(), Arc::clone(&log));
        let gives_up = self.gives_up;
        let files = RemoteFiles::new(manifest, move |lane| {
            pastes.lock().unwrap().push(Arc::clone(lane.transfer()));
            let conn = current.lock().unwrap().clone();
            if gives_up && lane.resumes() {
                lane.transfer().end(TransferEnd::Unreachable);
            } else {
                runtime.spawn(fetch(conn, hello.clone(), copy, lane));
            }
        });
        Ok((files, log))
    }

    fn sending(&self, n: usize) -> Arc<Transfer> {
        Arc::clone(&self.sending.lock().unwrap()[n])
    }
}

type Log = Arc<Mutex<Vec<Arc<Transfer>>>>;

/// How `transfer` ends, which must not take long.
async fn end_of(transfer: &Transfer) -> TransferEnd {
    let ended = tokio::time::timeout(Duration::from_secs(10), transfer.wait()).await;
    ended.expect("the transfer goes on")
}

/// Runs `job` where it may wait, as a program that pastes does.
async fn paste<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> T {
    let done = tokio::task::spawn_blocking(job);
    let done = tokio::time::timeout(Duration::from_secs(60), done).await;
    done.expect("the paste hangs").unwrap()
}

/// All of one file, in pieces of odd sizes.
fn read_all(files: &Arc<RemoteFiles>, entry: usize) -> Result<Vec<u8>, FileReadError> {
    let mut file = files.open(entry).map_err(FileReadError::Ended)?;
    let (mut all, mut sizes) = (Vec::new(), [1, 4_096, 65_536, 300_001].iter().cycle());
    loop {
        let mut buf = vec![0; *sizes.next().unwrap()];
        match file.read(all.len() as u64, &mut buf)? {
            0 => return Ok(all),
            got => all.extend_from_slice(&buf[..got]),
        }
    }
}

/// Everything, file by file in order, as File Explorer reads it.
fn read_every_file(files: &Arc<RemoteFiles>) -> Vec<Result<Vec<u8>, FileReadError>> {
    let entries = files.manifest().entries().iter().enumerate();
    let of_files = entries.filter(|(_, e)| !e.dir).map(|(n, _)| n);
    of_files.map(|n| read_all(files, n)).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tree_arrives_exact() {
    let dir = Folder::new();
    let contents = [
        ("d/one", noise(1, 1)),
        ("d/block", noise(2, FILE_BLOCK_BYTES)),
        ("d/block and one", noise(3, FILE_BLOCK_BYTES + 1)),
        ("d/in/none", Vec::new()),
        ("d/in/large", noise(4, 41 * FILE_BLOCK_BYTES + 17)),
        ("last ünï", noise(5, 1_000)),
    ];
    let mut found = ["d", "d/in", "d/nothing"].map(|p| dir.folder(p)).to_vec();
    found.extend(contents.iter().map(|(path, bytes)| dir.file(path, bytes)));
    let link = Link::new(found.clone()).await;
    let (files, pastes) = link.files(COPY).await.unwrap();
    let listed = files.manifest().entries().iter();
    let listed: Vec<_> = listed
        .map(|e| (&e.path, e.size, e.modified, e.dir))
        .collect();
    let copied: Vec<_> = found
        .iter()
        .map(|f| (&f.path, f.size, f.modified, f.dir))
        .collect();
    assert_eq!(listed, copied);

    let reader = Arc::clone(&files);
    let pasted = paste(move || read_every_file(&reader)).await;
    for ((path, wanted), got) in contents.iter().zip(pasted) {
        assert!(got.as_ref() == Ok(wanted), "{path} is different");
    }
    // One channel did it all, and both PCs know that it is done.
    let total = files.manifest().total_bytes();
    let here = pastes.lock().unwrap().clone();
    assert_eq!(here.len(), 1);
    assert_eq!(end_of(&here[0]).await, TransferEnd::Finished);
    // The first channel was for the list.
    let there = link.sending(1);
    assert_eq!(end_of(&there).await, TransferEnd::Finished);
    assert_eq!((here[0].at().1, there.at().1), (total, total));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_stops_the_sender() {
    let dir = Folder::new();
    let link = Link::new(vec![dir.large("big", 512 << 20)]).await;
    let (files, pastes) = link.files(COPY).await.unwrap();
    let start = |files: &Arc<RemoteFiles>| {
        let mut file = files.open(0).unwrap();
        move || {
            assert!(file.read(0, &mut [0; 1_000]).unwrap() > 0);
            file
        }
    };
    let on = |mut file: RemoteFile| {
        move || {
            let mut at = 1_000;
            loop {
                match file.read(at, &mut [0; 100_000]) {
                    Ok(got) => at += got as u64,
                    Err(e) => return (at, e),
                }
            }
        }
    };
    // Cancelled where it is pasted.
    let file = paste(start(&files)).await;
    pastes.lock().unwrap()[0].end(TransferEnd::Cancelled);
    let (_, error) = paste(on(file)).await;
    assert_eq!(error, FileReadError::Ended(TransferEnd::Cancelled));
    let there = link.sending(1);
    assert_eq!(end_of(&there).await, TransferEnd::EndedThere);
    assert!(there.at().1 < 64 << 20, "{:?}", there.at());

    // Cancelled where the files are.
    let file = paste(start(&files)).await;
    let there = link.sending(2);
    there.end(TransferEnd::Cancelled);
    let (at, error) = paste(on(file)).await;
    assert_eq!(error, FileReadError::Ended(TransferEnd::EndedThere));
    assert!(at < 64 << 20, "{at}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_connection_ends_the_paste() {
    let dir = Folder::new();
    let mut link = Link::new(vec![dir.large("big", 512 << 20)]).await;
    link.gives_up = true;
    let (files, pastes) = link.files(COPY).await.unwrap();
    let away = link.away.clone();
    let error = paste(move || {
        let mut file = files.open(0).unwrap();
        let mut at = file.read(0, &mut [0; 1_000]).unwrap() as u64;
        away.close(0, b"gone");
        loop {
            match file.read(at, &mut [0; 100_000]) {
                Ok(got) => at += got as u64,
                Err(e) => return e,
            }
        }
    });
    assert_eq!(error.await, FileReadError::Ended(TransferEnd::Unreachable));
    let here = Arc::clone(&pastes.lock().unwrap()[0]);
    assert_eq!(end_of(&here).await, TransferEnd::LinkLost);
    assert_eq!(end_of(&link.sending(1)).await, TransferEnd::LinkLost);
}

/// The connection breaks in the middle of a file and again between two. The
/// paste goes on where it was each time.
#[tokio::test(flavor = "multi_thread")]
async fn a_paste_goes_on_over_a_new_connection() {
    let dir = Folder::new();
    let long = noise(9, 30_000_000);
    let found = vec![
        dir.file("a", b"a"),
        dir.file("long", &long),
        dir.file("b", b"b"),
    ];
    let mut link = Link::new(found).await;
    let (files, pastes) = link.files(COPY).await.unwrap();
    let (at_a_break, mut breaks) = tokio::sync::mpsc::channel(1);
    let (mended, mending) = std::sync::mpsc::channel();
    let pasting = tokio::task::spawn_blocking(move || {
        files.set_pasting(true);
        assert_eq!(read_all(&files, 0), Ok(b"a".to_vec()));
        let mut file = files.open(1).unwrap();
        let mut got = vec![0; long.len()];
        let (mut at, mut broken) = (0, false);
        while at < long.len() {
            at += file.read(at as u64, &mut got[at..]).unwrap();
            if at > 10_000_000 && !broken {
                broken = true;
                at_a_break.blocking_send(()).unwrap();
            }
        }
        assert!(got == long);
        drop(file);
        at_a_break.blocking_send(()).unwrap();
        mending.recv().unwrap();
        assert_eq!(read_all(&files, 2), Ok(b"b".to_vec()));
    });
    for _ in 0..2 {
        breaks.recv().await.unwrap();
        link.away.close(0, b"gone");
        tokio::time::sleep(Duration::from_millis(600)).await;
        link.again().await;
    }
    // Only the second one is waited for.
    mended.send(()).unwrap();
    pasting.await.unwrap();
    let last = Arc::clone(pastes.lock().unwrap().last().unwrap());
    assert_eq!(last.ended(), Some(TransferEnd::Finished));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_file_fails_alone() {
    let dir = Folder::new();
    let names = ["fine", "changed", "gone", "longer", "changing", "also fine"];
    let large = 64 << 20;
    let found: Vec<_> = names
        .iter()
        .map(|name| match *name {
            "changing" => dir.large(name, large),
            name => dir.file(name, name.as_bytes()),
        })
        .collect();
    let link = Link::new(found.clone()).await;
    let (files, pastes) = link.files(COPY).await.unwrap();
    let touch = |n: usize| {
        let file = fs::File::options().write(true).open(&found[n].source);
        let later = std::time::SystemTime::now() + Duration::from_secs(5);
        file.unwrap().set_modified(later).unwrap();
    };
    touch(1);
    fs::remove_file(&found[2].source).unwrap();
    fs::write(&found[3].source, b"longer than before").unwrap();
    let changing = found[4].source.clone();
    let got = paste(move || {
        let mut got: Vec<_> = (0..4).map(|n| read_all(&files, n)).collect();
        // This one changes while it is on its way.
        let mut file = files.open(4).unwrap();
        let mut at = file.read(0, &mut [0; 100]).unwrap() as u64;
        let file_there = fs::File::options().write(true).open(changing).unwrap();
        file_there.set_len(1 << 20).unwrap();
        drop(file_there);
        let ended = loop {
            match file.read(at, &mut [0; 100_000]) {
                Ok(0) => break Ok(Vec::new()),
                Ok(n) => at += n as u64,
                Err(e) => break Err(e),
            }
        };
        assert!(at < large, "all of it came");
        drop(file);
        got.push(ended);
        got.push(read_all(&files, 5));
        got
    });
    let changed = Err(FileReadError::File(FileTrouble::Changed));
    let gone = Err(FileReadError::File(FileTrouble::Unreadable));
    let fine = |name: &str| Ok(name.as_bytes().to_vec());
    assert_eq!(
        got.await,
        [
            fine("fine"),
            changed.clone(),
            gone,
            changed.clone(),
            changed,
            fine("also fine"),
        ]
    );
    let here = Arc::clone(&pastes.lock().unwrap()[0]);
    let there = link.sending(1);
    for transfer in [&here, &there] {
        assert_eq!(end_of(transfer).await, TransferEnd::Finished);
        assert_eq!(transfer.failed(), 4);
    }
    assert_eq!(pastes.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_can_be_left_out_or_read_again() {
    let dir = Folder::new();
    let contents: Vec<_> = (0..6).map(|n| noise(n, 700_000 + n as usize)).collect();
    let files = contents.iter().enumerate();
    let found = files
        .map(|(n, bytes)| dir.file(&n.to_string(), bytes))
        .collect();
    let link = Link::new(found).await;
    let (files, pastes) = link.files(COPY).await.unwrap();
    let count = move || pastes.lock().unwrap().len();
    paste(move || {
        // Half of one, then on with a later one, and that one again.
        let mut half = files.open(0).unwrap();
        assert!(half.read(0, &mut [0; 300_000]).unwrap() > 0);
        drop(half);
        for n in [3, 3, 4] {
            assert!(read_all(&files, n).as_ref() == Ok(&contents[n]), "{n}");
        }
        assert_eq!(count(), 1);
        // Back to the start: that is another paste. Programs may also move
        // around within a file.
        assert!(read_all(&files, 0).as_ref() == Ok(&contents[0]));
        assert_eq!(count(), 2);
        let mut file = files.open(5).unwrap();
        for at in [600_000, 10, 10, 699_000] {
            let mut buf = [0; 500];
            let got = file.read(at as u64, &mut buf).unwrap();
            assert!(got > 0 && buf[..got] == contents[5][at..at + got], "{at}");
        }
        assert_eq!(file.read(700_005, &mut [0; 10]), Ok(0));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_pastes_at_once_do_not_mix() {
    let dir = Folder::new();
    let contents: Vec<_> = (0..5).map(|n| noise(n, 900_000)).collect();
    let files = contents.iter().enumerate();
    let found = files
        .map(|(n, bytes)| dir.file(&n.to_string(), bytes))
        .collect();
    let link = Link::new(found).await;
    let (files, pastes) = link.files(COPY).await.unwrap();
    let one = Arc::clone(&files);
    let (one, two) = tokio::join!(
        paste(move || read_every_file(&one)),
        paste(move || read_every_file(&files)),
    );
    let wanted: Vec<_> = contents.into_iter().map(Ok).collect();
    assert!(one == wanted && two == wanted);
    assert_eq!(pastes.lock().unwrap().len(), 2);
}

/// File Explorer may wait for an answer in the middle of a paste for as
/// long as it takes. The rest of Yoink does not wait with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_paste_holds_little_and_holds_nothing_up() {
    let dir = Folder::new();
    let link = Link::new(vec![dir.large("big", 512 << 20)]).await;
    let (files, _) = link.files(COPY).await.unwrap();
    let mut file = files.open(0).unwrap();
    let mut file = paste(move || {
        assert!(file.read(0, &mut [0; 10]).unwrap() > 0);
        file
    })
    .await;
    let there = link.sending(1);
    let mut sent = 0;
    while there.at().1 > sent {
        sent = there.at().1;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert!(sent < 32 << 20, "{sent} bytes on their way");
    let start = Instant::now();
    link.files(COPY).await.unwrap();
    link.away.send_datagram(b"moved").unwrap();
    let moved = tokio::time::timeout(Duration::from_secs(2), link.here.read_datagram()).await;
    assert_eq!(moved.unwrap().unwrap()[..], b"moved"[..]);
    assert!(start.elapsed() < Duration::from_secs(2));
    // And it goes on where it was.
    let went_on = paste(move || (0..100).all(|n| file.read(10 + n, &mut [0]) == Ok(1)));
    assert!(went_on.await);
}

/// Invariant I7: an id nobody was given gets neither names nor contents.
#[tokio::test(flavor = "multi_thread")]
async fn only_offered_files_are_served() {
    let dir = Folder::new();
    let link = Link::new(vec![dir.file("secret", b"secret")]).await;
    assert_eq!(link.files(COPY + 1).await.unwrap_err(), TransferEnd::Gone);
    let manifest = fetch_list(&link.here, &link.hello, COPY).await.unwrap();
    let (conn, hello) = (link.here.clone(), link.hello.clone());
    let runtime = tokio::runtime::Handle::current();
    let files = RemoteFiles::new(manifest, move |lane| {
        runtime.spawn(fetch(conn.clone(), hello.clone(), COPY + 1, lane));
    });
    let got = paste(move || read_all(&files, 0)).await;
    assert_eq!(got, Err(FileReadError::Ended(TransferEnd::Gone)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_breaks_the_rules_is_cut_off() {
    let dir = Folder::new();
    let link = Link::new(vec![dir.folder("d"), dir.file("a", &[7; 10])]).await;
    // Asking for what is not there.
    for (entry, offset) in [(2, 0), (1, 11), (u32::MAX, 0)] {
        let (mut tx, mut rx, _) = link.here.open_transfer(&link.hello).await.unwrap();
        tx.send(&TransferMessage::Open { copy: COPY })
            .await
            .unwrap();
        tx.send(&TransferMessage::Get { entry, offset })
            .await
            .unwrap();
        let ended = rx.recv().await;
        assert!(matches!(ended, Err(TransportError::Cancelled)), "{ended:?}");
        let last = Arc::clone(link.sending.lock().unwrap().last().unwrap());
        assert_eq!(end_of(&last).await, TransferEnd::Broken);
    }
    // Sending more than the file has.
    let manifest = fetch_list(&link.here, &link.hello, COPY).await.unwrap();
    let files = RemoteFiles::new(manifest, |lane| {
        let block = TransferMessage::Block {
            entry: 1,
            offset: 0,
            bytes: vec![7; 11],
        };
        lane.pretend(block);
    });
    let got = paste(move || read_all(&files, 1)).await;
    assert_eq!(got, Err(FileReadError::Ended(TransferEnd::Broken)));
}

/// Whether it was cancelled in the middle of a file or between two: no later
/// one is handed out. Some programs stop when one is refused, others ask for
/// each of them and then say that they are done.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_paste_gets_no_further_file() {
    let dir = Folder::new();
    let mut found = Vec::from(["a", "b", "c", "d"].map(|name| dir.file(name, name.as_bytes())));
    found.insert(1, dir.large("large", 64 << 20));
    let link = Link::new(found).await;
    for (in_the_middle, asks_for_all) in
        [(false, false), (true, false), (false, true), (true, true)]
    {
        let (files, pastes) = link.files(COPY).await.unwrap();
        let reader = Arc::clone(&files);
        paste(move || {
            reader.set_pasting(asks_for_all);
            assert_eq!(read_all(&reader, 0), Ok(b"a".to_vec()));
            let mut large = reader.open(1).unwrap();
            if in_the_middle {
                assert!(large.read(0, &mut [0; 10]).unwrap() > 0);
            }
            pastes.lock().unwrap()[0].end(TransferEnd::Cancelled);
            if in_the_middle {
                let error = FileReadError::Ended(TransferEnd::Cancelled);
                assert_eq!(large.read(10, &mut [0; 10]), Err(error));
            }
            drop(large);
            for later in 2..if asks_for_all { 5 } else { 3 } {
                assert_eq!(reader.open(later).unwrap_err(), TransferEnd::Cancelled);
                reader.tidy();
            }
            if asks_for_all {
                reader.set_pasting(false);
            }
            assert_eq!(pastes.lock().unwrap().len(), 1);
        })
        .await;
        // Pasting again is not cancelled.
        let again = paste(move || read_every_file(&files)).await;
        assert_eq!(again.len(), 5);
        assert!(again.iter().all(Result::is_ok), "{in_the_middle}");
    }
}

/// Yoink quits, perhaps while a paste waits for its PC to come back, and nobody
/// dials any more. Each file is told, also an empty one that needs no channel.
#[tokio::test(flavor = "multi_thread")]
async fn a_paste_ends_when_nobody_dials_any_more() {
    let dir = Folder::new();
    let found = [("a", "a"), ("b", "b"), ("empty", "")];
    let found = found.map(|(name, bytes)| dir.file(name, bytes.as_bytes()));
    let link = Link::new(found.into()).await;
    let manifest = fetch_list(&link.here, &link.hello, COPY).await.unwrap();
    let files = RemoteFiles::new(manifest, drop);
    files.set_pasting(true);
    let got = paste(move || read_every_file(&files)).await;
    let ended = FileReadError::Ended(TransferEnd::Unreachable);
    assert_eq!(got, [Err(ended), Err(ended), Err(ended)]);
}

/// Windows does not say when a program gives up, so a paste that does not
/// read on is ended after a while. File Explorer may only have been asking
/// whether to replace a file: then it goes on where it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_paste_that_was_given_up_can_go_on() {
    let dir = Folder::new();
    let long = noise(5, 3_000_000);
    let found = vec![
        dir.file("a", b"a"),
        dir.file("long", &long),
        dir.file("b", b"b"),
    ];
    let link = Link::new(found).await;
    let (files, pastes) = link.files(COPY).await.unwrap();
    let give_up = move |n: usize| {
        let paste = Arc::clone(&pastes.lock().unwrap()[n]);
        assert!(!paste.is_awaited());
        paste.end(TransferEnd::GivenUp);
        paste
    };
    let reader = Arc::clone(&files);
    let last = paste(move || {
        // Between two files.
        assert_eq!(read_all(&reader, 0), Ok(b"a".to_vec()));
        give_up(0);
        reader.tidy();
        // In the middle of one.
        let mut file = reader.open(1).unwrap();
        let mut got = vec![0; long.len()];
        let mut at = file.read(0, &mut got).unwrap();
        give_up(1);
        while at < long.len() {
            at += file.read(at as u64, &mut got[at..]).unwrap();
        }
        assert!(got == long);
        drop(file);
        assert_eq!(read_all(&reader, 2), Ok(b"b".to_vec()));
        give_up(2)
    })
    .await;
    assert_eq!(last.ended(), Some(TransferEnd::Finished));
    // One for the list.
    for (n, how) in [(1, TransferEnd::EndedThere), (2, TransferEnd::EndedThere)] {
        assert_eq!(end_of(&link.sending(n)).await, how);
    }
    assert_eq!(end_of(&link.sending(3)).await, TransferEnd::Finished);

    // A program says that it is done, though it has left out a file.
    let (files, pastes) = link.files(COPY).await.unwrap();
    let reader = Arc::clone(&files);
    paste(move || {
        reader.set_pasting(true);
        read_all(&reader, 0).unwrap();
        reader.set_pasting(false);
    })
    .await;
    let last = Arc::clone(&pastes.lock().unwrap()[0]);
    assert_eq!(end_of(&last).await, TransferEnd::GivenUp);
    assert_eq!(end_of(&link.sending(5)).await, TransferEnd::EndedThere);
}

/// Another program named the files, so each is opened with the rights of the
/// user, never with those that Yoink itself may have.
#[tokio::test(flavor = "multi_thread")]
async fn files_are_opened_with_the_users_rights_or_not_at_all() {
    /// The user's rights can be had twice.
    struct Few(AtomicUsize);
    impl UserRights for Few {
        fn run(&self, work: &mut dyn FnMut()) {
            if self.0.fetch_add(1, Ordering::SeqCst) < 2 {
                work();
            }
        }
    }
    let dir = Folder::new();
    let found = ["a", "b", "c"].map(|name| dir.file(name, name.as_bytes()));
    let rights = Arc::new(Few(AtomicUsize::new(0)));
    let link = Link::with_rights(found.to_vec(), rights).await;
    let (files, _) = link.files(COPY).await.unwrap();
    let all = paste(move || read_every_file(&files)).await;
    let unreadable = Err(FileReadError::File(FileTrouble::Unreadable));
    assert_eq!(all, [Ok(b"a".to_vec()), Ok(b"b".to_vec()), unreadable]);
}

#[test]
fn names_no_pc_would_take_are_left_out() {
    let dir = Folder::new();
    let mut found = vec![dir.folder("d"), dir.file("d/a", b"a"), dir.file("b", b"b")];
    for (n, bad) in ["d/a:b", "nul", "d./x", "x\u{202E}y"].iter().enumerate() {
        found.push(FoundFile {
            path: (*bad).to_owned(),
            ..dir.file(&format!("bad{n}"), b"")
        });
    }
    let found = FoundFiles {
        files: found,
        links: 1,
        unreadable: 2,
        unnamed: 3,
    };
    let files = OfferedFiles::new(found, Arc::new(OwnRights));
    let paths = files.manifest().entries().iter().map(|e| e.path.as_str());
    assert_eq!(paths.collect::<Vec<_>>(), ["d", "d/a", "b"]);
    assert_eq!(files.manifest().left_out(), 4 + 6);
}

/// Sends a cursor position every few milliseconds the way the files go.
/// Returns how long each took, in order of size.
async fn cursor_delays(link: &Link, moves: usize) -> Vec<Duration> {
    let (away, here) = (link.away.clone(), link.here.clone());
    let start = Instant::now();
    let sent = tokio::spawn(async move {
        for _ in 0..moves {
            let now = start.elapsed().as_micros() as u64;
            away.send_datagram(&now.to_be_bytes()).unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let mut delays = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(1), here.read_datagram()).await {
            Ok(at) => {
                let at = u64::from_be_bytes(at.unwrap()[..].try_into().unwrap());
                delays.push(start.elapsed() - Duration::from_micros(at));
            }
            // On a busy PC the sender may pause for longer than that.
            Err(_) if sent.is_finished() => break,
            Err(_) => {}
        }
    }
    sent.await.unwrap();
    delays.sort();
    delays
}

/// The cursor shares the connection with the files. Without them a position
/// takes a fraction of a millisecond here.
#[tokio::test(flavor = "multi_thread")]
async fn the_cursor_stays_smooth_during_a_transfer() {
    let dir = Folder::new();
    let size = 256 << 20;
    let link = Link::new(vec![dir.large("big", size)]).await;
    let (files, pastes) = link.files(COPY).await.unwrap();
    let copy = tokio::spawn(paste(move || {
        let (mut at, mut buf) = (0, vec![0; 1 << 20]);
        let mut file = files.open(0).unwrap();
        while at < size {
            at += file.read(at, &mut buf).unwrap() as u64;
        }
    }));
    let delays = cursor_delays(&link, 150).await;
    copy.await.unwrap();
    // A busy PC loses some; the next one makes up for it.
    assert!(delays.len() >= 75, "{} arrived", delays.len());
    let middle = delays[delays.len() / 2];
    assert!(middle < Duration::from_millis(150), "{middle:?}");
    assert_eq!(
        pastes.lock().unwrap()[0].ended(),
        Some(TransferEnd::Finished)
    );
}
