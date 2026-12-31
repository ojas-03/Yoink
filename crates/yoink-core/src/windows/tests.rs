//! One end of the channel against a peer that does not follow the rules.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Mutex;

use yoink_layout::PxPoint;
use yoink_media::{FilmPart, Patch};
use yoink_net::AcceptedChannel;
use yoink_platform::{CursorShape, ShownAccess, ShownState};
use yoink_proto::Capabilities;
use yoink_testkit::FakeWindows;

use super::*;
use crate::files::tests::{Pc, connect};

/// What was painted last.
#[derive(Default)]
struct Wall(Mutex<Option<Picture>>);

impl ShownWindow for Wall {
    fn paint(&self, patch: &Patch) -> bool {
        let mut now = Picture::new(1, 1).unwrap();
        patch.paint_into(&mut now);
        *self.0.lock().unwrap() = Some(now);
        true
    }
    fn size(&self) -> Option<(u32, u32)> {
        None
    }

    fn set_title(&self, _title: &str) {}
    fn set_scale(&self, _scale: WindowScale) {}
    fn set_state(&self, _state: ShownState) {}
    fn shows_films(&self) -> bool {
        true
    }
    fn play(&self, _part: &FilmPart) -> bool {
        true
    }
    fn set_access(&self, _access: ShownAccess) {}
    fn set_cursor(&self, _shape: CursorShape) {}
    fn take_in_hand(&self, _: (u32, u32), _: u16) {}
    fn put_down(&self, _: (u32, u32), _: u16, _: PxPoint) {}
    fn move_along(&self) {}
    fn leave_hand(&self) {}
    fn minimize(&self) {}
    fn close(&self) {}
}

/// The other ends of a [`Line`].
type LineEnds = (
    oneshot::Sender<WindowEnd>,
    mpsc::Receiver<News>,
    mpsc::UnboundedSender<WindowMessage>,
);

fn line() -> (Line, LineEnds) {
    let (stop, stopped) = oneshot::channel();
    let (tell, told) = mpsc::channel(4);
    let (say, out) = mpsc::unbounded_channel();
    let line = Line {
        stop: stopped,
        tell,
        out,
    };
    (line, (stop, told, say))
}

fn letter() -> Opening {
    Opening {
        id: 7,
        title: "Letter".into(),
        scale: None,
    }
}

type Ends = (PeerConnection, Hello, PeerConnection, Hello, (Pc, Pc));

async fn two_pcs() -> Ends {
    let (mut a, mut b) = (Pc::new(), Pc::new());
    for pc in [&mut a, &mut b] {
        pc.hello.capabilities = Capabilities::WINDOWS;
    }
    a.pins.insert(b.hello.device.cert_fp);
    b.pins.insert(a.hello.device.cert_fp);
    let (at_a, at_b) = connect(&a, &b).await;
    (at_a, a.hello.clone(), at_b, b.hello.clone(), (a, b))
}

async fn accept(conn: &PeerConnection, hello: &Hello) -> (WindowSender, WindowReceiver) {
    match conn.accept_any_channel(hello).await.unwrap() {
        AcceptedChannel::Window(tx, rx, _) => (tx, rx),
        other => panic!("{other:?}"),
    }
}

/// Lets `says` talk to a PC that shows windows. Returns what came of it, and
/// what was painted.
async fn against<F: Future<Output = ()>>(
    says: impl FnOnce(WindowSender, WindowReceiver) -> F,
) -> (ChannelEnd, Option<Picture>) {
    let (at_a, a, at_b, b, _pcs) = two_pcs().await;
    let wall = Arc::new(Wall::default());
    let (line, _ends) = line();
    let shown = Arc::clone(&wall);
    let here = async {
        let channel = accept(&at_a, &a).await;
        take_in(channel, shown, line).await
    };
    let there = async {
        let (tx, rx, _) = at_b.open_window(&b).await.unwrap();
        says(tx, rx).await;
    };
    let (end, ()) = tokio::join!(here, there);
    let painted = wall.0.lock().unwrap().take();
    (end, painted)
}

/// A picture without an end, and messages that only the other side may send.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_that_breaks_the_rules_is_cut_off() {
    let (end, _) = against(async |mut tx, _rx| {
        let bytes = vec![0; PICTURE_PART_BYTES];
        let part = WindowMessage::Part { last: false, bytes };
        // Fails as soon as the other side has had enough.
        for _ in 0..=MAX_PACKET_BYTES / PICTURE_PART_BYTES + 8 {
            if tx.send(&part).await.is_err() {
                return;
            }
        }
    })
    .await;
    assert_eq!(end, ChannelEnd::Broken);
    for msg in [
        WindowMessage::Taken { films: true },
        WindowMessage::Arrived { start_over: false },
    ] {
        let (end, _) = against(async |mut tx, _rx| {
            let _ = tx.send(&msg).await;
        })
        .await;
        assert_eq!(end, ChannelEnd::Broken, "{msg:?}");
    }
}

/// It is asked for a whole picture instead, and that is shown.
#[tokio::test(flavor = "multi_thread")]
async fn a_picture_of_no_use_is_asked_for_again() {
    let mut picture = Picture::new(90, 40).unwrap();
    picture.bytes_mut().fill(77);
    let sent = picture.clone();
    let (end, painted) = against(async |mut tx, mut rx| {
        let mut answers = Vec::new();
        for bytes in [
            b"no picture at all".to_vec(),
            Packet::of_tiles(TileEncoder::default().encode(&sent).unwrap()),
        ] {
            let part = WindowMessage::Part { last: true, bytes };
            tx.send(&part).await.unwrap();
            answers.push(rx.recv().await.unwrap());
        }
        answers.push(rx.recv().await.unwrap());
        let arrived = |start_over| Some(WindowMessage::Arrived { start_over });
        assert_eq!(
            answers,
            [
                Some(WindowMessage::Taken { films: true }),
                arrived(true),
                arrived(false)
            ]
        );
        let why = WindowEnd::Closed;
        tx.send(&WindowMessage::End { why }).await.unwrap();
    })
    .await;
    assert_eq!(end, ChannelEnd::Said(WindowEnd::Closed));
    assert_eq!(painted, Some(picture));
}

/// Answers to pictures that were never sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_flood_of_answers_is_cut_off() {
    let (at_a, a, at_b, b, _pcs) = two_pcs().await;
    let windows = FakeWindows::default();
    let window = windows.open(1, "Letter", Picture::new(10, 10).unwrap());
    let camera = Camera::new(Arc::new(windows), window).unwrap();
    let (line, _ends) = line();
    let here = show(at_a, a, letter(), camera, line);
    let there = async {
        let (mut tx, mut rx) = accept(&at_b, &b).await;
        assert_eq!(opened(&mut rx, false).await, Some(letter()));
        while tx
            .send(&WindowMessage::Arrived { start_over: false })
            .await
            .is_ok()
        {}
    };
    let ((end, _camera), ()) = tokio::join!(here, there);
    assert_eq!(end, ChannelEnd::Broken);
}

/// After a broken connection the other PC gets the whole picture at once, even
/// if nothing has changed since. From then on again one at a time.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_connection_begins_from_scratch() {
    let (at_a, a, at_b, b, pcs) = two_pcs().await;
    let windows = FakeWindows::default();
    let window = windows.open(1, "Letter", Picture::new(10, 10).unwrap());
    let mut camera = Camera::new(Arc::new(windows.clone()), window).unwrap();
    let mut ends = (at_a, at_b);
    for round in 1..=4u8 {
        let (line, _ends) = line();
        let here = show(ends.0.clone(), a.clone(), letter(), camera, line);
        let there = async {
            let (mut tx, mut rx) = accept(&ends.1, &b).await;
            opened(&mut rx, false).await.unwrap();
            tx.send(&WindowMessage::Taken { films: false })
                .await
                .unwrap();
            let picture = async |rx: &mut WindowReceiver| match rx.recv().await {
                Ok(Some(WindowMessage::Part { last: true, bytes })) => match Packet::read(&bytes) {
                    Ok(Packet::Tiles(tiles)) => tiles.to_vec(),
                    other => panic!("round {round}: {other:?}"),
                },
                other => panic!("round {round}: {other:?}"),
            };
            let soon = Duration::from_secs(20);
            let first = timeout(soon, picture(&mut rx)).await.unwrap();
            let mut decoder = TileDecoder::default();
            decoder.decode(&first).unwrap();
            // It has something to do again, and more than once.
            let arrived = WindowMessage::Arrived { start_over: false };
            tx.send(&arrived).await.unwrap();
            for n in 0..5 {
                let mut next = Picture::new(10, 10).unwrap();
                next.bytes_mut().fill(round * 10 + n);
                windows.paint(window, next);
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            let second = timeout(soon, picture(&mut rx)).await.unwrap();
            decoder.decode(&second).unwrap();
            let third = timeout(Duration::from_millis(300), rx.recv()).await;
            assert!(third.is_err(), "round {round}: more than one at a time");
            if round % 2 == 0 {
                // The camera waits for the next change when the line goes dead.
                tx.send(&arrived).await.unwrap();
                timeout(soon, picture(&mut rx)).await.unwrap();
                tx.send(&arrived).await.unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            ends.1.close(0, b"broken");
        };
        let ((end, back), ()) = tokio::join!(here, there);
        assert_eq!(end, ChannelEnd::Lost);
        camera = back;
        ends = connect(&pcs.0, &pcs.1).await;
    }
}

/// Moves that have to wait are worth nothing but the last one. Nothing else is
/// left out, and nothing changes its place.
#[test]
fn only_the_last_move_in_a_row_counts() {
    let input = |input| WindowMessage::Input {
        by: WindowUser::Mine,
        focused: true,
        input,
    };
    let moved = |x| input(WindowInput::Move { x, y: 0 });
    let click = |down| {
        input(WindowInput::Button {
            button: 0,
            down,
            x: 9,
            y: 9,
        })
    };
    let (say, mut out) = mpsc::unbounded_channel();
    for msg in [
        moved(2),
        moved(3),
        click(true),
        moved(4),
        moved(5),
        click(false),
        moved(6),
    ] {
        say.send(msg).unwrap();
    }
    let all = with_the_rest(moved(1), &mut out);
    let wanted = [moved(3), click(true), moved(5), click(false), moved(6)];
    assert_eq!(all, wanted);
}

/// One big change is no film, and neither are many small ones. Many big ones are,
/// and soon after that already the first.
#[test]
fn a_film_begins_when_much_changes_often() {
    let mut pace = Pace::default();
    let all = 1_000_000;
    assert!(!pace.changed(all));
    pace.rested();
    assert!((0..100).all(|_| !pace.changed(5_000)));
    assert_eq!([all; 3].map(|n| pace.changed(n)), [false, false, true]);
    pace.filmed(100_000);
    pace.rested();
    assert!(pace.changed(all));
    // Not any more after a long rest.
    pace.filmed(100_000);
    (0..MOMENT).for_each(|_| pace.rested());
    assert!(!pace.changed(all));
}

/// Only the last part of a page moves: its parts are small, and the exact
/// pictures do. A film with little in it can look the same, and must not go to
/// and fro all the time.
#[test]
fn a_film_ends_when_little_changes() {
    let mut pace = Pace::default();
    let until_end = |pace: &mut Pace| (1..).find(|_| pace.filmed(SMALL)).unwrap();
    pace.filmed(SMALL + 1);
    assert_eq!(until_end(&mut pace), CALM);
    // It was a film after all, and then again and again.
    assert_eq!(until_end(&mut pace), CALM * 2);
    let last = (0..20).map(|_| until_end(&mut pace)).last();
    assert_eq!(last, Some(MOST_CALM));
    // One large part begins the count anew, a rest all of it.
    (1..MOST_CALM).for_each(|_| assert!(!pace.filmed(SMALL)));
    assert!(!pace.filmed(SMALL + 1));
    assert!(!pace.filmed(SMALL));
    pace.rested();
    assert_eq!(until_end(&mut pace), CALM);
}
