//! Windows of this PC on others, and of others here (phase 6).
//!
//! A PC only ever gets a window that the user has sent there: it cannot ask for
//! one, nor for what windows there are (I7). The window itself stays where it
//! is, as it is.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};
use yoink_net::{PeerConnection, WindowReceiver, WindowSender};
use yoink_platform::{ShownEvent, ShownId, ShownState, ShownWindow, WindowId};
use yoink_proto::{Capabilities, DeviceId, WindowEnd};

use super::Engine;
use super::net::NetEvent;
use crate::contract::{
    Notice, RoomState, ShareDirection, SharedWindow, SharedWindowState, WindowTrouble,
};
use crate::windows::{Camera, ChannelEnd, News, show, take_in, turn_down};

/// As many windows go out at a time, and as many come in.
const MAX_WINDOWS: usize = 4;
/// How long a window waits for a PC that is out of reach: as long as copies do.
const RESUME_MS: u64 = 30_000;
/// The PC that shows it waits longer, because the two may notice the loss at
/// different times.
const PATIENT_MS: u64 = 45_000;
/// Windows that were sent back while their PC was away. It does not know yet.
const SENT_BACK: usize = 16;
/// How long the other PCs may take to learn that Yoink quits.
const LAST_WORD: Duration = Duration::from_secs(1);

/// The windows that go out and come in.
#[derive(Default)]
pub(super) struct WindowShare {
    all: Vec<Shared>,
    /// The last number given to a window or a channel.
    last: u64,
    sent_back: VecDeque<(DeviceId, u64)>,
}

/// One of them.
struct Shared {
    /// Its name on this PC.
    number: u64,
    peer: DeviceId,
    /// Its name between the two PCs. Nobody can guess it.
    id: u64,
    title: String,
    state: SharedWindowState,
    side: Side,
    link: Link,
}

enum Side {
    /// It is a window of this PC.
    Ours(WindowId),
    /// It is one of the other PC, shown here.
    Theirs(Here),
}

/// A window here that shows one of another PC. It closes with this, whoever
/// may still be painting it.
struct Here(Arc<dyn ShownWindow>);

impl Drop for Here {
    fn drop(&mut self) {
        self.0.close();
    }
}

enum Link {
    /// There is a channel, with a number of its own.
    Up {
        channel: u64,
        stop: oneshot::Sender<WindowEnd>,
        task: JoinHandle<()>,
    },
    /// There is none. It waits for one until then.
    Down { until: u64, camera: Option<Camera> },
}

impl Shared {
    fn is_ours(&self) -> bool {
        matches!(self.side, Side::Ours(_))
    }

    fn on_channel(&self, number: u64) -> bool {
        matches!(self.link, Link::Up { channel, .. } if channel == number)
    }

    fn set_state(&mut self, state: SharedWindowState) {
        self.state = state;
        if let Side::Theirs(window) = &self.side {
            window.0.set_state(match state {
                SharedWindowState::Connecting | SharedWindowState::Live => ShownState::Live,
                SharedWindowState::Minimized => ShownState::Minimized,
                SharedWindowState::Away => ShownState::Away,
            });
        }
    }

    fn about(&self) -> SharedWindow {
        SharedWindow {
            id: self.number,
            peer: self.peer,
            direction: if self.is_ours() {
                ShareDirection::Out
            } else {
                ShareDirection::In
            },
            window: match self.side {
                Side::Ours(window) => Some(window),
                Side::Theirs(_) => None,
            },
            title: self.title.clone(),
            state: self.state,
        }
    }

    /// The channel's end of a window that ends here.
    fn why(&self) -> WindowEnd {
        if self.is_ours() {
            WindowEnd::Stopped
        } else {
            WindowEnd::SentBack
        }
    }
}

/// What the tasks that work on windows report, and the windows themselves.
pub(super) enum WindowsEvent {
    /// A peer wants to show a window here.
    Asked {
        /// Who.
        peer: DeviceId,
        /// Its name for it.
        id: u64,
        /// What it calls itself.
        title: String,
        /// Its channel.
        channel: (WindowSender, WindowReceiver),
    },
    /// Something is new on a channel.
    News {
        /// Which.
        channel: u64,
        /// What.
        news: News,
    },
    /// A channel is over.
    Ended {
        /// Which.
        channel: u64,
        /// Why.
        end: ChannelEnd,
        /// On the side of the window: to go on with.
        camera: Option<Camera>,
    },
    /// The user did something with a window that shows one of another PC.
    Shown(ShownEvent),
}

/// On both sides.
impl Engine {
    /// Something happened to windows.
    pub(super) fn on_windows(&mut self, event: WindowsEvent) {
        match event {
            WindowsEvent::Asked {
                peer,
                id,
                title,
                channel,
            } => self.on_window_asked(peer, id, title, channel),
            WindowsEvent::News { channel, news } => self.on_window_news(channel, news),
            WindowsEvent::Ended {
                channel,
                end,
                camera,
            } => self.on_channel_ended(channel, end, camera),
            WindowsEvent::Shown(ShownEvent::Closed(ShownId(number))) => self.end_window(number),
        }
        self.publish_windows();
    }

    /// Whether the user lets windows go to `peer` and come from it.
    fn may_share_windows_with(&self, peer: DeviceId) -> bool {
        let allowed = self.settings.per_device.get(&peer.to_hex());
        !self.settings.sharing_paused && allowed.is_none_or(|perms| perms.allow_windows)
    }

    /// The showing of a window ends here. The window itself stays open.
    pub(super) fn end_window(&mut self, number: u64) {
        let Some(at) = self.windows.all.iter().position(|w| w.number == number) else {
            return;
        };
        let window = self.windows.all.remove(at);
        let (peer, why) = (window.peer, window.why());
        tracing::info!(peer = %peer.short_hex(), ?why, "a window is not shown any more");
        match window.link {
            Link::Up { stop, .. } => {
                let _ = stop.send(why);
            }
            Link::Down { .. } => {
                self.windows.sent_back.truncate(SENT_BACK - 1);
                self.windows.sent_back.push_front((peer, window.id));
            }
        }
    }

    /// Lets `work` have a channel, and reports what comes of it.
    fn channel<F>(
        &mut self,
        work: impl FnOnce(oneshot::Receiver<WindowEnd>, mpsc::Sender<News>) -> F,
    ) -> Link
    where
        F: Future<Output = (ChannelEnd, Option<Camera>)> + Send + 'static,
    {
        self.windows.last += 1;
        let (channel, net) = (self.windows.last, self.net_tx.clone());
        let (stop, stopped) = oneshot::channel();
        let (tell, mut told) = mpsc::channel(4);
        let work = work(stopped, tell);
        let task = tokio::spawn(async move {
            let pass_on = async {
                while let Some(news) = told.recv().await {
                    report(&net, WindowsEvent::News { channel, news }).await;
                }
            };
            let ((end, camera), ()) = tokio::join!(work, pass_on);
            let ended = WindowsEvent::Ended {
                channel,
                end,
                camera,
            };
            report(&net, ended).await;
        });
        Link::Up {
            channel,
            stop,
            task,
        }
    }

    fn on_window_news(&mut self, channel: u64, news: News) {
        let mut all = self.windows.all.iter_mut();
        let Some(window) = all.find(|w| w.on_channel(channel)) else {
            return;
        };
        match news {
            News::Taken | News::Minimized(false) => window.set_state(SharedWindowState::Live),
            News::Minimized(true) => window.set_state(SharedWindowState::Minimized),
            News::Title(title) => {
                if let Side::Theirs(shown) = &window.side {
                    shown.0.set_title(&title);
                }
                window.title = title;
            }
        }
    }

    fn on_channel_ended(&mut self, channel: u64, end: ChannelEnd, camera: Option<Camera>) {
        let mut all = self.windows.all.iter();
        let Some(at) = all.position(|w| w.on_channel(channel)) else {
            return;
        };
        let now = self.clock.now_ms();
        let window = &mut self.windows.all[at];
        let (peer, ours) = (window.peer, window.is_ours());
        tracing::info!(peer = %peer.short_hex(), ours, ?end, "the channel of a window is over");
        if end == ChannelEnd::Lost {
            let patience = if ours { RESUME_MS } else { PATIENT_MS };
            window.link = Link::Down {
                until: now + patience,
                camera,
            };
            window.set_state(SharedWindowState::Away);
            return;
        }
        self.windows.all.remove(at);
        let trouble = match end {
            ChannelEnd::Said(WindowEnd::Refused) | ChannelEnd::Broken => WindowTrouble::Refused,
            ChannelEnd::Said(WindowEnd::TooMany) => WindowTrouble::TooMany,
            ChannelEnd::Said(WindowEnd::NoPictures) => WindowTrouble::NoPictures,
            // Somebody wanted that.
            _ => return,
        };
        if ours {
            self.raise_trouble(peer, trouble);
        }
    }

    /// The windows' share of the control tick.
    pub(super) fn windows_tick(&mut self) {
        let alone = self.room_state() == RoomState::Idle;
        let all = self.windows.all.iter();
        let over = all.filter(|w| {
            let stays = !alone && self.may_share_windows_with(w.peer) && !self.has_left(w.peer);
            !stays
        });
        for number in over.map(|w| w.number).collect::<Vec<_>>() {
            self.end_window(number);
        }
        self.connect_windows();
        self.publish_windows();
    }

    fn publish_windows(&mut self) {
        let now: Vec<SharedWindow> = self.windows.all.iter().map(Shared::about).collect();
        if self.view.windows != now {
            self.view.windows = now;
            self.dirty = true;
        }
    }

    /// Ends all of them, and waits a moment until the other PCs know. Once
    /// Yoink is gone, they could only wait for it to come back.
    pub(super) async fn end_windows(&mut self) {
        let mut tasks = Vec::new();
        for window in std::mem::take(&mut self.windows.all) {
            let why = window.why();
            if let Link::Up { stop, task, .. } = window.link {
                let _ = stop.send(why);
                tasks.push(task);
            }
        }
        let end = Instant::now() + LAST_WORD;
        for task in tasks {
            let _ = timeout_at(end, task).await;
        }
    }
}

/// Out: windows of this PC.
impl Engine {
    /// The user wants to see `window` on `peer`.
    pub(super) fn show_window(&mut self, window: WindowId, peer: DeviceId) {
        if let Err(why) = self.start_showing(window, peer) {
            self.raise_trouble(peer, why);
        }
        self.windows_tick();
    }

    fn start_showing(&mut self, window: WindowId, peer: DeviceId) -> Result<(), WindowTrouble> {
        let ours = || self.windows.all.iter().filter(|w| w.is_ours());
        let same = |w: &Shared| matches!(w.side, Side::Ours(id) if id == window);
        if ours().any(|w| w.peer == peer && same(w)) {
            return Ok(());
        }
        if self.settings.sharing_paused {
            return Err(WindowTrouble::Paused);
        }
        if !self.may_share_windows_with(peer) {
            return Err(WindowTrouble::NotAllowed);
        }
        if ours().count() >= MAX_WINDOWS {
            return Err(WindowTrouble::TooMany);
        }
        let catalog = self.input.as_ref().and_then(|input| input.windows.clone());
        let catalog = catalog.ok_or(WindowTrouble::NoPictures)?;
        let about = catalog.info(window).ok_or(WindowTrouble::Closed)?;
        let camera = Camera::new(catalog, window).map_err(|_| WindowTrouble::NoPictures)?;
        self.windows.last += 1;
        self.windows.all.push(Shared {
            number: self.windows.last,
            peer,
            id: rand::random(),
            title: about.title,
            state: SharedWindowState::Connecting,
            side: Side::Ours(window),
            link: Link::Down {
                until: self.clock.now_ms() + RESUME_MS,
                camera: Some(camera),
            },
        });
        // Two members of a room need not be connected yet.
        self.ensure_peer_link(peer);
        Ok(())
    }

    fn raise_trouble(&mut self, peer: DeviceId, why: WindowTrouble) {
        tracing::info!(peer = %peer.short_hex(), ?why, "a window is not shown there");
        let peer_name = self.member_name(peer).unwrap_or_default();
        self.raise(Notice::WindowNotShown { peer_name, why });
    }

    /// Opens channels for the windows of this PC that have none, and gives up
    /// those that have waited long enough, on either side.
    fn connect_windows(&mut self) {
        let now = self.clock.now_ms();
        let (mut all, mut troubles) = (std::mem::take(&mut self.windows.all), Vec::new());
        all.retain_mut(|window| {
            let Link::Down { until, camera } = &mut window.link else {
                return true;
            };
            let (peer, ours) = (window.peer, matches!(window.side, Side::Ours(_)));
            let session = self.sessions.get(&peer);
            let caps = session.map_or(Capabilities::default(), |s| s.capabilities);
            let conn = self.links.get(&peer).cloned();
            let conn = conn.filter(|conn| conn.close_reason().is_none());
            // Before both have introduced themselves there are no capabilities.
            let conn = conn.filter(|_| caps != Capabilities::default());
            let why = if conn.is_some() && !caps.contains(Capabilities::WINDOWS) {
                WindowTrouble::OldVersion
            } else if now >= *until {
                WindowTrouble::Unreachable
            } else {
                if let Some(conn) = conn.filter(|_| ours)
                    && let Some(camera) = camera.take()
                {
                    window.link =
                        self.open_channel(conn, (window.id, window.title.clone()), camera);
                }
                return true;
            };
            if ours {
                troubles.push((peer, why));
            }
            false
        });
        self.windows.all = all;
        for (peer, why) in troubles {
            self.raise_trouble(peer, why);
        }
    }

    /// Shows a window through a new channel on `conn`.
    fn open_channel(&mut self, conn: PeerConnection, about: (u64, String), camera: Camera) -> Link {
        let hello = self.local_hello();
        self.channel(move |stop, tell| async move {
            let Some(hello) = hello else {
                return (ChannelEnd::Lost, Some(camera));
            };
            let (end, camera) = show(conn, hello, about, camera, stop, tell).await;
            (end, Some(camera))
        })
    }
}

/// In: windows of other PCs.
impl Engine {
    /// A peer wants to show a window here. It may be one that is here already,
    /// after its connection broke.
    fn on_window_asked(
        &mut self,
        peer: DeviceId,
        id: u64,
        title: String,
        (tx, rx): (WindowSender, WindowReceiver),
    ) {
        let at = match self.place_for(peer, id, &title) {
            Ok(at) => at,
            Err(why) => {
                tracing::info!(peer = %peer.short_hex(), ?why, "a window is not taken");
                tokio::spawn(turn_down(tx, why));
                return;
            }
        };
        let Side::Theirs(window) = &self.windows.all[at].side else {
            return;
        };
        let window = Arc::clone(&window.0);
        window.set_title(&title);
        let link = self.channel(move |stop, tell| async move {
            (take_in((tx, rx), window, stop, tell).await, None)
        });
        let shared = &mut self.windows.all[at];
        shared.title = title;
        shared.link = link;
        shared.set_state(SharedWindowState::Live);
    }

    /// The place in the list of the window that `peer` calls `id`, or of a new
    /// one for it.
    fn place_for(&mut self, peer: DeviceId, id: u64, title: &str) -> Result<usize, WindowEnd> {
        if !self.may_share_windows_with(peer) {
            return Err(WindowEnd::Refused);
        }
        if self.windows.sent_back.contains(&(peer, id)) {
            return Err(WindowEnd::SentBack);
        }
        let all = &self.windows.all;
        let known = |w: &Shared| !w.is_ours() && w.peer == peer && w.id == id;
        if let Some(at) = all.iter().position(known) {
            return Ok(at);
        }
        // After a broken connection the room may take longer than the window.
        let mut roster = self.room.iter().flat_map(|room| room.roster());
        if !roster.any(|m| m.device_id == peer && m.online) {
            return Err(WindowEnd::Refused);
        }
        if all.iter().filter(|w| !w.is_ours()).count() >= MAX_WINDOWS {
            return Err(WindowEnd::TooMany);
        }
        let from = self.member_name(peer).unwrap_or_default();
        let number = self.windows.last + 1;
        let stage = self.input.as_mut().and_then(|input| input.stage.as_mut());
        let window = stage.and_then(|stage| stage.open(ShownId(number), title, &from));
        let window = window.ok_or(WindowEnd::Refused)?;
        tracing::info!(peer = %peer.short_hex(), "a window of another PC is shown");
        self.windows.last = number;
        self.windows.all.push(Shared {
            number,
            peer,
            id,
            title: title.to_owned(),
            state: SharedWindowState::Live,
            side: Side::Theirs(Here(window)),
            link: Link::Down {
                until: self.clock.now_ms() + PATIENT_MS,
                camera: None,
            },
        });
        Ok(self.windows.all.len() - 1)
    }
}

/// An engine that has stopped does not need it.
async fn report(net: &mpsc::Sender<NetEvent>, event: WindowsEvent) {
    let _ = net.send(NetEvent::Windows(Box::new(event))).await;
}

/// Reports what users do with the windows that show those of other PCs.
pub(super) async fn forward_shown(
    events: async_channel::Receiver<ShownEvent>,
    net: mpsc::Sender<NetEvent>,
) {
    while let Ok(event) = events.recv().await {
        report(&net, WindowsEvent::Shown(event)).await;
    }
}
