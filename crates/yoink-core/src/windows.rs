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
use yoink_media::{MAX_PACKET_BYTES, Picture, TileDecoder, TileEncoder};
use yoink_net::{PeerConnection, WindowReceiver, WindowSender};
use yoink_platform::{Look, ShownWindow, WindowCatalog, WindowGone, WindowId, WindowView};
use yoink_proto::{
    CursorShape, Hello, PICTURE_PART_BYTES, WindowAccess, WindowEnd, WindowInput, WindowMessage,
    WindowUser,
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
    /// with this number nothing is known.
    Everything(u32),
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
        let film = move || {
            if let Ok(first) = todo.recv()
                && let Err(gone) = windows
                    .view(window)
                    .and_then(|view| film(view, first, &todo, &out))
            {
                let _ = out.blocking_send((0, Shot::Gone(gone)));
            }
        };
        let thread = std::thread::Builder::new().name("yoink-camera".into());
        thread.spawn(film)?;
        Ok(Self {
            orders,
            shots,
            connections: 0,
        })
    }
}

/// Does what a [`Camera`] is told, until nobody wants pictures any more or the
/// window is gone.
fn film(
    mut view: Box<dyn WindowView>,
    mut order: Order,
    todo: &std_mpsc::Receiver<Order>,
    out: &mpsc::Sender<(u32, Shot)>,
) -> Result<(), WindowGone> {
    let mut encoder = TileEncoder::default();
    let (mut picture, mut any) = (Picture::new(1, 1).ok_or(WindowGone::Refused)?, false);
    let (mut title, mut minimized) = (view.title(), false);
    let (mut connection, mut owed) = (0, false);
    loop {
        if let Order::Everything(number) = order {
            encoder.start_over();
            (connection, owed, minimized) = (number, true, false);
        }
        let look = view.next(&mut picture)?;
        any |= look == Look::New;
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
        let wanted = look == Look::New || owed && any;
        let packet = wanted.then(|| encoder.encode(&picture)).flatten();
        let done = packet.is_some();
        for shot in shots.into_iter().chain(packet.map(Shot::Picture)) {
            if out.blocking_send((connection, shot)).is_err() {
                return Ok(());
            }
        }
        // Until there is a picture the order stands, unless a new connection
        // has another one.
        let next = if done {
            owed = false;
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

/// Shows a window on the PC at the other end of `conn`, as `id` and called
/// `title`, until something ends it. Gives the camera back: after a broken
/// connection it goes on with the next one.
pub async fn show(
    conn: PeerConnection,
    hello: Hello,
    (id, title): (u64, String),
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
            if tx.send(&show).await.is_err() {
                return ChannelEnd::Lost;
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
    loop {
        let order = match rx.recv().await {
            Ok(Some(WindowMessage::Taken)) => {
                let _ = tell.send(News::Taken).await;
                Order::Everything(connection)
            }
            Ok(Some(WindowMessage::Arrived { start_over: true })) => Order::Everything(connection),
            Ok(Some(WindowMessage::Arrived { start_over: false })) => Order::Next,
            Ok(Some(WindowMessage::Input { by, focused, input })) => {
                let _ = tell.send(News::Input { by, focused, input }).await;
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

/// The first message on the channel of a window: its id and name.
pub async fn opened(rx: &mut WindowReceiver) -> Option<(u64, String)> {
    match rx.recv().await {
        Ok(Some(WindowMessage::Show { id, title })) => Some((id, title)),
        _ => None,
    }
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
    let Some(painter) = Painter::new(window) else {
        return last_word(&mut tx, WindowEnd::Refused).await;
    };
    if tx.send(&WindowMessage::Taken).await.is_err() {
        return ChannelEnd::Lost;
    }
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

/// A message and all that wait behind it. Of several moves in a row only the
/// last one matters.
fn with_the_rest(
    first: WindowMessage,
    out: &mut mpsc::UnboundedReceiver<WindowMessage>,
) -> Vec<WindowMessage> {
    let moves = |msg: &WindowMessage| {
        let WindowMessage::Input { input, .. } = msg else {
            return false;
        };
        matches!(input, WindowInput::Move { .. })
    };
    let mut all = vec![first];
    while let Ok(next) = out.try_recv() {
        if moves(&next) && all.last().is_some_and(moves) {
            all.pop();
        }
        all.push(next);
    }
    all
}

/// A packet, and where to say whether it was of any use.
type Job = (Vec<u8>, oneshot::Sender<bool>);

/// Unpacks pictures and paints them, on a thread of its own.
struct Painter(std_mpsc::Sender<Job>);

impl Painter {
    fn new(window: Arc<dyn ShownWindow>) -> Option<Self> {
        let (jobs, todo) = std_mpsc::channel::<Job>();
        let paint = move || {
            let mut decoder = TileDecoder::default();
            while let Ok((packet, done)) = todo.recv() {
                let changed = decoder.decode(&packet);
                if let (Ok(changed), Some(picture)) = (&changed, decoder.picture()) {
                    window.paint(picture, changed);
                }
                let _ = done.send(changed.is_ok());
            }
        };
        let thread = std::thread::Builder::new().name("yoink-painter".into());
        thread.spawn(paint).ok().map(|_| Self(jobs))
    }

    /// Returns once it is on the screen; `false` when it was of no use.
    async fn paint(&self, packet: Vec<u8>) -> bool {
        let (done, painted) = oneshot::channel();
        self.0.send((packet, done)).is_ok() && painted.await.unwrap_or(false)
    }
}
