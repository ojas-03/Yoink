//! The two ends of a window that is shown on another PC (phase 6).
//!
//! On the PC with the window a thread takes its pictures and packs them
//! ([`Camera`]), and a task sends them ([`show`]). On the other one a task
//! takes them in ([`take_in`]), and a thread unpacks and paints them. The next
//! picture is only taken when the last one is on that screen: whatever is slow
//! means fewer pictures, and never old ones.

#[cfg(test)]
mod tests;

use std::sync::mpsc::{self as std_mpsc, TryRecvError, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use yoink_media::{Changes, FilmPart, MAX_PACKET_BYTES, Packet, Picture, TileDecoder, TileEncoder};
use yoink_net::{PeerConnection, WindowReceiver, WindowSender};
use yoink_platform::{
    FilmLook, Look, ShownWindow, WindowCatalog, WindowGone, WindowId, WindowScale, WindowView,
};
use yoink_proto::{
    Carried, CursorShape, DeviceId, Hello, PICTURE_PART_BYTES, WindowAccess, WindowEnd,
    WindowInput, WindowMessage, WindowUser,
};

/// How long the last word of either side may take.
const LAST_WORD: Duration = Duration::from_secs(1);

/// What is new about a window, on both of its ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum News {
    /// The other PC shows it.
    Taken,
    /// It calls itself this now.
    Title(String),
    /// Whether it is minimised.
    Minimized(bool),
    /// On the side of the window: something was done in it over there.
    Input {
        /// By whom.
        by: WindowUser,
        /// The window has the focus over there.
        focused: bool,
        /// What.
        input: WindowInput,
    },
    /// On the other side: our own user works in it like a visitor of the PC it
    /// is from, with this number, or does no longer.
    Visit(Option<u32>),
    /// On the other side: how the cursor looks now.
    Cursor(CursorShape),
    /// On the other side: whether it can be used.
    Access(WindowAccess),
    /// On the other side: how large things are in it now.
    Scale(WindowScale),
    /// On the other side: it was taken by its own title bar.
    Pulled,
    /// On the other side: its own button was pressed that minimises it.
    Minimize,
    /// Files that are dragged out of it, or into it.
    Carry(Carried),
    /// On the side of the window: it is to be shown on this PC now, under this name,
    /// and no longer there.
    GoOn {
        /// Where.
        to: DeviceId,
        /// Its new name.
        id: u64,
    },
}

/// Why its channel is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelEnd {
    /// One of the two PCs has said so.
    Said(WindowEnd),
    /// The connection broke.
    Lost,
    /// The other PC did not keep to the protocol.
    Broken,
}

/// Takes pictures of a window, on a thread of its own, one for each order.
pub struct Camera {
    orders: std_mpsc::SyncSender<Order>,
    /// With the number of the connection they are for.
    shots: mpsc::Receiver<(u32, Shot)>,
    connections: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    /// What has changed since the last one.
    Next,
    /// All of it, and all there is to say: at the other end of the connection
    /// with this number nothing is known. It may show films.
    Everything(u32, bool),
}

/// How a window introduces itself to another PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opening {
    /// Its name between the two PCs.
    pub id: u64,
    /// What it calls itself.
    pub title: String,
    /// How large things are in it, if both know of that.
    pub scale: Option<WindowScale>,
}

/// The same for the wire.
pub fn about(scale: WindowScale) -> WindowMessage {
    WindowMessage::About {
        dpi: scale.dpi.min(u16::MAX.into()) as u16,
        sizable: scale.sizable,
        whole: scale.whole,
    }
}

/// And back.
fn scale_of(msg: &WindowMessage) -> Option<WindowScale> {
    let WindowMessage::About {
        dpi,
        sizable,
        whole,
    } = *msg
    else {
        return None;
    };
    let dpi = dpi.into();
    Some(WindowScale {
        dpi,
        sizable,
        whole,
    })
}

/// Decides when a window is shown as a film: while much of it changes. Then an
/// exact picture is a hundred times as large. It loses the finest colours, so
/// the exact picture comes back as soon as there is a rest.
#[derive(Debug)]
struct Pace {
    /// How often in a row much has changed.
    busy: u32,
    /// How many parts of the film in a row were small, and how many of them
    /// end it.
    calm: u32,
    enough: u32,
    /// Rests since the last film.
    rests: u32,
}

/// So many pixels are much: a sixth of a small window, or a small film in one.
const MUCH: u32 = 50_000;
/// So often in a row, unless there was a film a moment ago.
const BUSY: u32 = 3;
/// How many rests a moment is: about ten seconds.
const MOMENT: u32 = 50;
/// After so many rests in a row the last picture is given up: about two seconds.
const QUIET: u32 = 10;
/// The most bytes of a part in which nearly nothing has changed.
const SMALL: usize = 1_500;
/// So many of those in a row, and at most as many.
const CALM: u32 = 10;
const MOST_CALM: u32 = 640;

impl Default for Pace {
    fn default() -> Self {
        Self {
            busy: 0,
            calm: 0,
            enough: CALM,
            rests: MOMENT,
        }
    }
}

impl Pace {
    /// So many pixels have changed. Whether a film shows that better.
    fn changed(&mut self, pixels: u32) -> bool {
        self.busy = if pixels < MUCH { 0 } else { self.busy + 1 };
        self.busy >= if self.rests < MOMENT { 1 } else { BUSY }
    }

    /// The next part of the film has this size. Whether nearly nothing changes
    /// any more, so that exact pictures do again. If they do not after all, it
    /// takes longer the next time.
    fn filmed(&mut self, bytes: usize) -> bool {
        (self.busy, self.rests) = (0, 0);
        self.calm = if bytes > SMALL { 0 } else { self.calm + 1 };
        let ends = self.calm >= self.enough;
        if ends {
            self.calm = 0;
            self.enough = MOST_CALM.min(self.enough * 2);
        }
        ends
    }

    /// Nothing has changed for a while.
    fn rested(&mut self) {
        (self.busy, self.calm, self.enough) = (0, 0, CALM);
        self.rests = self.rests.saturating_add(1);
    }
}

enum Shot {
    Picture(Vec<u8>),
    News(News),
    Gone(WindowGone),
}

impl Camera {
    /// Does not even look at the window before it is told to.
    pub fn new(windows: Arc<dyn WindowCatalog>, window: WindowId) -> std::io::Result<Self> {
        // One order for each picture, and one to begin with.
        let (orders, todo) = std_mpsc::sync_channel(2);
        let (out, shots) = mpsc::channel(1);
        let work = move || {
            if let Ok(first) = todo.recv()
                && let Err(gone) = windows
                    .view(window)
                    .and_then(|view| take_pictures(view, first, &todo, &out))
            {
                let _ = out.blocking_send((0, Shot::Gone(gone)));
            }
        };
        let thread = std::thread::Builder::new().name("yoink-camera".into());
        thread.spawn(work)?;
        Ok(Self {
            orders,
            shots,
            connections: 0,
        })
    }
}

/// What a [`Camera`] knows about the film of its window.
#[derive(Debug, Default)]
struct Film {
    pace: Pace,
    /// The other PC can show it.
    allowed: bool,
    running: bool,
    /// The next part has to begin it.
    anew: bool,
    /// It is over, and the exact picture comes next, however much that is.
    settles: bool,
    /// How many of its parts could not be shown.
    failures: u32,
}

impl Film {
    /// At the other end nothing is known (any more).
    fn start_over(&mut self, allowed: bool) {
        self.allowed = allowed && self.failures < 2;
        (self.running, self.anew, self.settles) = (false, true, false);
    }

    /// The next part, while it runs. Without one it is over.
    fn next(&mut self, view: &mut dyn WindowView) -> Result<Option<FilmPart>, WindowGone> {
        if !self.running {
            return Ok(None);
        }
        let look = view.next_as_film(self.anew)?;
        if let FilmLook::Part(part) = look {
            self.anew = false;
            self.settles = self.pace.filmed(part.bytes.len());
            self.running = !self.settles;
            return Ok(Some(part));
        }
        if look == FilmLook::Same {
            self.pace.rested();
        }
        (self.running, self.settles) = (false, true);
        Ok(None)
    }

    /// Whether a film shows these changes better, and what comes after them.
    fn begins(&mut self, changes: &Changes, view: &mut dyn WindowView) -> bool {
        if std::mem::take(&mut self.settles) || changes.is_whole() {
            return false;
        }
        let much = self.pace.changed(changes.pixels());
        self.running = much && self.allowed && view.can_film();
        self.running
    }
}

/// Does what a [`Camera`] is told, until nobody wants pictures any more or the
/// window is gone.
fn take_pictures(
    mut view: Box<dyn WindowView>,
    mut order: Order,
    todo: &std_mpsc::Receiver<Order>,
    out: &mpsc::Sender<(u32, Shot)>,
) -> Result<(), WindowGone> {
    let mut encoder = TileEncoder::default();
    let nothing = || Picture::new(1, 1).ok_or(WindowGone::Refused);
    let (mut picture, mut rests) = (nothing()?, 0);
    let (mut title, mut minimized) = (view.title(), false);
    let mut connection = 0;
    let (mut film, mut was_film) = (Film::default(), false);
    loop {
        if let Order::Everything(number, films) = order {
            encoder.start_over();
            view.again();
            if number != connection {
                film.failures = 0;
            } else if was_film {
                film.failures += 1;
            }
            film.start_over(films);
            (connection, minimized) = (number, false);
        }
        let (mut part, mut tiles) = (film.next(&mut *view)?, None);
        let mut look = Look::New;
        if part.is_none() {
            look = view.next(&mut picture)?;
            if look == Look::New {
                rests = 0;
                let changes = encoder.compare(&picture);
                if film.begins(&changes, &mut *view) {
                    part = film.next(&mut *view)?;
                }
                if part.is_none() {
                    tiles = encoder.pack(&picture, changes);
                }
            } else if look == Look::Same {
                film.pace.rested();
                rests += 1;
                if rests == QUIET {
                    // It takes as much memory as a program that does something.
                    picture = nothing()?;
                }
            }
        }
        was_film = part.is_some();
        let mut shots = Vec::new();
        let now = view.title();
        if now != title {
            title.clone_from(&now);
            shots.push(Shot::News(News::Title(now)));
        }
        let hidden = look == Look::Minimized;
        if hidden != minimized {
            minimized = hidden;
            shots.push(Shot::News(News::Minimized(hidden)));
        }
        let packet = part.map(Packet::of_film).or(tiles.map(Packet::of_tiles));
        let done = packet.is_some();
        for shot in shots.into_iter().chain(packet.map(Shot::Picture)) {
            if out.blocking_send((connection, shot)).is_err() {
                return Ok(());
            }
        }
        // Until there is a picture the order stands, unless a new connection
        // has another one.
        let next = if done {
            todo.recv().map_err(|_| TryRecvError::Disconnected)
        } else {
            todo.try_recv()
        };
        order = match next {
            Ok(order) => order,
            Err(TryRecvError::Empty) => Order::Next,
            Err(TryRecvError::Disconnected) => return Ok(()),
        };
    }
}

/// Shows a window on the PC at the other end of `conn` until something ends it. Gives
/// the camera back: after a broken connection it goes on with the next one.
pub async fn show(
    conn: PeerConnection,
    hello: Hello,
    Opening { id, title, scale }: Opening,
    mut camera: Camera,
    line: Line,
) -> (ChannelEnd, Camera) {
    let Line { stop, tell, out } = line;
    let Ok((mut tx, mut rx, _)) = conn.open_window(&hello).await else {
        return (ChannelEnd::Lost, camera);
    };
    tx.go_later();
    camera.connections += 1;
    let connection = camera.connections;
    let Camera { orders, shots, .. } = &mut camera;
    // Why it ends, if that is said here.
    let said = OnceLock::new();
    let end = {
        let mut hears = std::pin::pin!(hear(&mut rx, connection, orders, &tell));
        let speaks = async {
            let show = WindowMessage::Show { id, title };
            for msg in [Some(show), scale.map(about)].into_iter().flatten() {
                if tx.send(&msg).await.is_err() {
                    return ChannelEnd::Lost;
                }
            }
            let why = match speak(&mut tx, connection, shots, stop, &tell, out).await {
                Ok(why) => why,
                Err(end) => return end,
            };
            let _ = said.set(why);
            last_word(&mut tx, why).await
        };
        tokio::select! {
            end = &mut hears => end,
            // Whoever hangs up may have said why.
            end = speaks => match end {
                ChannelEnd::Lost => timeout(LAST_WORD, hears).await.unwrap_or(end),
                end => end,
            },
        }
    };
    // The other PC hangs up once it knows, and that may be noticed first.
    let end = said.get().map_or(end, |why| ChannelEnd::Said(*why));
    (end, camera)
}

/// What comes back from the other PC.
async fn hear(
    rx: &mut WindowReceiver,
    connection: u32,
    orders: &std_mpsc::SyncSender<Order>,
    tell: &mpsc::Sender<News>,
) -> ChannelEnd {
    let mut films = false;
    loop {
        let order = match rx.recv().await {
            Ok(Some(WindowMessage::Taken { films: can })) => {
                let _ = tell.send(News::Taken).await;
                films = can;
                Order::Everything(connection, films)
            }
            Ok(Some(WindowMessage::Arrived { start_over: true })) => {
                Order::Everything(connection, films)
            }
            Ok(Some(WindowMessage::Arrived { start_over: false })) => Order::Next,
            Ok(Some(WindowMessage::Input { by, focused, input })) => {
                let _ = tell.send(News::Input { by, focused, input }).await;
                continue;
            }
            Ok(Some(WindowMessage::Carry { what })) => {
                let _ = tell.send(News::Carry(what)).await;
                continue;
            }
            Ok(Some(WindowMessage::GoOn { to, id })) => {
                let _ = tell.send(News::GoOn { to, id }).await;
                continue;
            }
            Ok(Some(WindowMessage::End { why })) => return ChannelEnd::Said(why),
            Ok(Some(_)) => return ChannelEnd::Broken,
            Ok(None) | Err(_) => return ChannelEnd::Lost,
        };
        // A camera that has ended says so itself.
        if let Err(TrySendError::Full(_)) = orders.try_send(order) {
            return ChannelEnd::Broken;
        }
    }
}

/// Sends what the camera sees, until there is a reason to end that.
async fn speak(
    tx: &mut WindowSender,
    connection: u32,
    shots: &mut mpsc::Receiver<(u32, Shot)>,
    mut stop: oneshot::Receiver<WindowEnd>,
    tell: &mpsc::Sender<News>,
    mut out: mpsc::UnboundedReceiver<WindowMessage>,
) -> Result<WindowEnd, ChannelEnd> {
    loop {
        let shot = tokio::select! {
            shot = shots.recv() => shot,
            Some(msg) = out.recv() => {
                if tx.send(&msg).await.is_err() {
                    return Err(ChannelEnd::Lost);
                }
                continue;
            }
            why = &mut stop => return match why {
                Ok(why) => Ok(why),
                Err(_) => Err(ChannelEnd::Lost),
            },
        };
        let shot = match shot {
            // For an earlier connection. The end of the window counts for all.
            Some((number, Shot::Picture(_) | Shot::News(_))) if number != connection => continue,
            shot => shot.map(|(_, shot)| shot),
        };
        match shot {
            Some(Shot::Picture(packet)) => {
                let mut parts = packet.chunks(PICTURE_PART_BYTES).peekable();
                while let Some(bytes) = parts.next() {
                    let last = parts.peek().is_none();
                    let bytes = bytes.to_vec();
                    if tx.send(&WindowMessage::Part { last, bytes }).await.is_err() {
                        return Err(ChannelEnd::Lost);
                    }
                    if let Ok(why) = stop.try_recv() {
                        return Ok(why);
                    }
                }
            }
            Some(Shot::News(news)) => {
                let msg = match news.clone() {
                    News::Title(title) => WindowMessage::Title { title },
                    News::Minimized(now) => WindowMessage::Minimized { now },
                    // A camera sees nothing else.
                    _ => continue,
                };
                let _ = tell.send(news).await;
                if tx.send(&msg).await.is_err() {
                    return Err(ChannelEnd::Lost);
                }
            }
            Some(Shot::Gone(WindowGone::Refused)) => return Ok(WindowEnd::NoPictures),
            Some(Shot::Gone(WindowGone::Closed)) | None => return Ok(WindowEnd::Closed),
        }
    }
}

/// Says why it is over, and waits a moment until the other PC knows.
async fn last_word(tx: &mut WindowSender, why: WindowEnd) -> ChannelEnd {
    let _ = timeout(LAST_WORD, async {
        tx.send(&WindowMessage::End { why }).await?;
        tx.finish_and_wait().await
    })
    .await;
    ChannelEnd::Said(why)
}

/// Turns down a window that another PC wants to show here.
pub async fn turn_down(mut tx: WindowSender, why: WindowEnd) {
    last_word(&mut tx, why).await;
}

/// What comes first on the channel of a window. The other PC `scales` if it knows of the
/// scale of windows, and so does this one.
pub async fn opened(rx: &mut WindowReceiver, scales: bool) -> Option<Opening> {
    let Ok(Some(WindowMessage::Show { id, title })) = rx.recv().await else {
        return None;
    };
    let scale = if scales {
        let scale = rx.recv().await.ok().flatten();
        Some(scale.as_ref().and_then(scale_of)?)
    } else {
        None
    };
    Some(Opening { id, title, scale })
}

/// What the engine has of a channel, seen from the task that works on it.
pub struct Line {
    /// Ends it, for this reason.
    pub stop: oneshot::Receiver<WindowEnd>,
    /// Hears what is new.
    pub tell: mpsc::Sender<News>,
    /// What else there is to say to the other PC.
    pub out: mpsc::UnboundedReceiver<WindowMessage>,
}

/// Shows what comes through the channel in `window`, until something ends it.
pub async fn take_in(
    (mut tx, mut rx): (WindowSender, WindowReceiver),
    window: Arc<dyn ShownWindow>,
    line: Line,
) -> ChannelEnd {
    let Line {
        mut stop,
        tell,
        mut out,
    } = line;
    let Some(mut painter) = Painter::new(window) else {
        return last_word(&mut tx, WindowEnd::Refused).await;
    };
    let films = painter.shows_films().await;
    // If that fails, listening tells why.
    let _ = tx.send(&WindowMessage::Taken { films }).await;
    let (arrived, mut answers) = mpsc::channel(1);
    let mut hears = std::pin::pin!(async {
        let mut packet = Vec::new();
        loop {
            match rx.recv().await {
                Ok(Some(WindowMessage::Part { last, bytes })) => {
                    if packet.len() + bytes.len() > MAX_PACKET_BYTES {
                        return ChannelEnd::Broken;
                    }
                    packet.extend(bytes);
                    if last {
                        let start_over = !painter.paint(std::mem::take(&mut packet)).await;
                        let _ = arrived.send(WindowMessage::Arrived { start_over }).await;
                    }
                }
                Ok(Some(msg)) => {
                    let news = match msg {
                        WindowMessage::Title { title } => News::Title(title),
                        WindowMessage::Minimized { now } => News::Minimized(now),
                        WindowMessage::Visit { number } => News::Visit(number),
                        WindowMessage::Cursor { shape } => News::Cursor(shape),
                        WindowMessage::Access { access } => News::Access(access),
                        about @ WindowMessage::About { .. } => {
                            let Some(scale) = scale_of(&about) else {
                                return ChannelEnd::Broken;
                            };
                            News::Scale(scale)
                        }
                        WindowMessage::Pulled => News::Pulled,
                        WindowMessage::Minimize => News::Minimize,
                        WindowMessage::Carry { what } => News::Carry(what),
                        WindowMessage::End { why } => return ChannelEnd::Said(why),
                        _ => return ChannelEnd::Broken,
                    };
                    let _ = tell.send(news).await;
                }
                Ok(None) | Err(_) => return ChannelEnd::Lost,
            }
        }
    });
    // Why it ends, if that is said here.
    let said = OnceLock::new();
    let speaks = async {
        loop {
            let first = tokio::select! {
                Some(msg) = answers.recv() => msg,
                Some(msg) = out.recv() => msg,
                why = &mut stop => return match why {
                    Ok(why) => {
                        let _ = said.set(why);
                        last_word(&mut tx, why).await
                    }
                    // The window has got another channel.
                    Err(_) => ChannelEnd::Lost,
                },
            };
            for msg in with_the_rest(first, &mut out) {
                if tx.send(&msg).await.is_err() {
                    return ChannelEnd::Lost;
                }
            }
        }
    };
    let end = tokio::select! {
        end = &mut hears => end,
        // Whoever hangs up may have said why.
        end = speaks => match end {
            ChannelEnd::Lost => timeout(LAST_WORD, hears).await.unwrap_or(end),
            end => end,
        },
    };
    said.get().map_or(end, |why| ChannelEnd::Said(*why))
}

/// A message and all that wait behind it. Of several moves or sizes in a row only the
/// last one matters.
fn with_the_rest(
    first: WindowMessage,
    out: &mut mpsc::UnboundedReceiver<WindowMessage>,
) -> Vec<WindowMessage> {
    let kind = |msg: &WindowMessage| {
        let WindowMessage::Input { input, .. } = msg else {
            return None;
        };
        match input {
            WindowInput::Move { .. } | WindowInput::Beside { .. } => Some("move"),
            WindowInput::Size { .. } => Some("size"),
            _ => None,
        }
    };
    let mut all = vec![first];
    while let Ok(next) = out.try_recv() {
        if kind(&next).is_some() && all.last().and_then(kind) == kind(&next) {
            all.pop();
        }
        all.push(next);
    }
    all
}

/// A packet, and where to say whether it was of any use.
type Job = (Vec<u8>, oneshot::Sender<bool>);

/// Unpacks pictures and paints them, on a thread of its own.
struct Painter {
    jobs: std_mpsc::Sender<Job>,
    /// The first thing it says: whether films can be shown.
    films: Option<oneshot::Receiver<bool>>,
}

impl Painter {
    fn new(window: Arc<dyn ShownWindow>) -> Option<Self> {
        let (jobs, todo) = std_mpsc::channel::<Job>();
        let (say, films) = oneshot::channel();
        let paint = move || {
            let _ = say.send(window.shows_films());
            let mut decoder = TileDecoder::default();
            while let Ok((packet, done)) = todo.recv() {
                let shown = match Packet::read(&packet) {
                    Ok(Packet::Film(part)) => window.play(&part),
                    Ok(Packet::Tiles(tiles)) => {
                        let patch = decoder.decode(tiles);
                        patch.is_ok_and(|patch| window.paint(&patch))
                    }
                    Err(_) => false,
                };
                let _ = done.send(shown);
            }
        };
        let thread = std::thread::Builder::new().name("yoink-painter".into());
        thread.spawn(paint).ok().map(|_| Self {
            jobs,
            films: Some(films),
        })
    }

    async fn shows_films(&mut self) -> bool {
        match self.films.take() {
            Some(films) => films.await.unwrap_or(false),
            None => false,
        }
    }

    /// Returns once it is on the screen; `false` when it was of no use.
    async fn paint(&self, packet: Vec<u8>) -> bool {
        let (done, painted) = oneshot::channel();
        self.jobs.send((packet, done)).is_ok() && painted.await.unwrap_or(false)
    }
}
