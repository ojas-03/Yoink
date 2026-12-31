//! Windows of this PC on others, and of others here (phase 6).
//!
//! A PC only ever gets a window that the user has sent there: it cannot ask for
//! one, nor for what windows there are (I7). The window itself stays open on its
//! PC, though it leaves the screen there (see `away`).

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};
use yoink_layout::PxPoint;
use yoink_net::{PeerConnection, WindowReceiver, WindowSender};
use yoink_platform::{
    AwayEvent, CursorShape, InputEvent, Return, ShownAccess, ShownEvent, ShownId, ShownInput,
    ShownState, ShownWindow, WindowId, WindowScale,
};
use yoink_proto::{
    BUTTON_LEFT, Capabilities, CursorShape as WireShape, DeviceId, InputMessage, WindowAccess,
    WindowEnd, WindowInput, WindowMessage, WindowUser,
};

use super::Engine;
use super::net::NetEvent;
use crate::contract::{
    Notice, RoomState, ShareDirection, SharedWindow, SharedWindowState, WindowTrouble,
};
use crate::control::{ControlPhase, button_code};
use crate::layout_wire::proto_device;
use crate::windows::{Camera, ChannelEnd, Line, News, Opening, about, show, take_in, turn_down};

/// As many windows go out at a time, and as many come in. One in which nothing happens
/// costs next to nothing.
pub(super) const MAX_WINDOWS: usize = 12;
/// How long a window waits for a PC that is out of reach: as long as copies do.
const RESUME_MS: u64 = 30_000;
/// The PC that shows it waits longer, because the two may notice the loss at
/// different times.
const PATIENT_MS: u64 = 45_000;
/// Once that PC is back, its window comes back within this time or not at all.
const BACK_MS: u64 = 5_000;
/// How long the PC of a window that was pulled on from here may take to end it here.
const HAND_ON_MS: u64 = 3_000;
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
    /// The PC a window of this one went to last.
    target: Option<DeviceId>,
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
    /// Whether it can be used on the other PC. For one of that PC: whether here.
    access: WindowAccess,
    /// It was pulled there with the mouse, so it leaves before the other PC has
    /// taken it.
    pulled: bool,
    /// It has gone on from here to a third PC. The one it is from ends it here, and if
    /// it does not do so until then, this PC does.
    gone_on: Option<u64>,
    side: Side,
    link: Link,
}

enum Side {
    /// It is a window of this PC. The other one was told this about its scale last.
    Ours(WindowId, Option<WindowScale>),
    /// It is one of the other PC, shown here.
    Theirs(Here),
}

/// A window here that shows one of another PC. It closes with this, whoever
/// may still be painting it.
struct Here {
    window: Arc<dyn ShownWindow>,
    /// The buttons and keys that are down in it.
    held: HashSet<(u16, u16, bool)>,
    /// It has the focus.
    focused: bool,
    /// The number of our own user's visit to the PC it is from, while he works
    /// in it.
    visit: Option<u32>,
}

impl Drop for Here {
    fn drop(&mut self) {
        self.window.close();
    }
}

impl Here {
    /// Keeps count of what is down.
    fn note(&mut self, input: &WindowInput) {
        let (what, down) = match *input {
            WindowInput::Button { button, down, .. } => ((button.into(), 0, false), down),
            WindowInput::Key {
                scan_code,
                vk,
                extended,
                down,
            } => ((scan_code, vk, extended), down),
            WindowInput::Release => return self.held.clear(),
            _ => return,
        };
        if down {
            self.held.insert(what);
        } else {
            self.held.remove(&what);
        }
    }
}

enum Link {
    /// There is a channel, with a number of its own.
    Up {
        channel: u64,
        stop: oneshot::Sender<WindowEnd>,
        /// Says something else to the other PC.
        out: mpsc::UnboundedSender<WindowMessage>,
        task: JoinHandle<()>,
    },
    /// There is none. It waits for one until then.
    Down { until: u64, camera: Option<Camera> },
}

impl Shared {
    fn is_ours(&self) -> bool {
        matches!(self.side, Side::Ours(..))
    }

    fn on_channel(&self, number: u64) -> bool {
        matches!(self.link, Link::Up { channel, .. } if channel == number)
    }

    fn set_state(&mut self, state: SharedWindowState) {
        self.state = state;
        if let Side::Theirs(window) = &self.side {
            window.window.set_state(match state {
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
                Side::Ours(window, _) => Some(window),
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
        /// What it says about it.
        opening: Opening,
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
    /// Something happened with a window that is away.
    Away(AwayEvent),
    /// Time to look at the window that is used from another PC.
    LookAgain,
    /// Time to look at the window that follows a cursor here.
    PressInHand,
}

/// On both sides.
impl Engine {
    /// Something happened to windows.
    pub(super) fn on_windows(&mut self, event: WindowsEvent) {
        match event {
            WindowsEvent::Asked {
                peer,
                opening,
                channel,
            } => self.on_window_asked(peer, opening, channel),
            WindowsEvent::News { channel, news } => self.on_window_news(channel, news),
            WindowsEvent::Ended {
                channel,
                end,
                camera,
            } => self.on_channel_ended(channel, end, camera),
            WindowsEvent::Shown(ShownEvent::Closed(ShownId(number))) => self.end_window(number),
            // Neither of the two changes what the user sees of windows.
            WindowsEvent::Shown(ShownEvent::Input(ShownId(number), input)) => {
                return self.pass_on(number, input);
            }
            WindowsEvent::Shown(ShownEvent::InHand(id)) => return self.on_shown_in_hand(id),
            WindowsEvent::Away(event) => self.on_away(event),
            WindowsEvent::LookAgain => return self.look_at_hands(),
            WindowsEvent::PressInHand => return self.press_in_hand(),
        }
        self.publish_windows();
    }

    /// Whether the user lets windows go to `peer` and come from it.
    pub(super) fn may_share_windows_with(&self, peer: DeviceId) -> bool {
        let allowed = self.settings.per_device.get(&peer.to_hex());
        !self.settings.sharing_paused && allowed.is_none_or(|perms| perms.allow_windows)
    }

    /// The showing of a window ends here. The window itself stays open.
    pub(super) fn end_window(&mut self, number: u64) {
        let Some(at) = self.windows.all.iter().position(|w| w.number == number) else {
            return;
        };
        self.let_go_of(number);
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

    /// The user of this PC does not want to show it any more, or to see it. If it
    /// is one of his own, he goes on with it.
    pub(super) fn end_window_here(&mut self, number: u64) {
        let mut all = self.windows.all.iter();
        if let Some(Side::Ours(id, _)) = all.find(|w| w.number == number).map(|w| &w.side) {
            self.returns_as(*id, Return::InFront);
        }
        self.end_window(number);
    }

    /// Lets `work` have a channel, and reports what comes of it.
    fn channel<F>(&mut self, work: impl FnOnce(Line) -> F) -> Link
    where
        F: Future<Output = (ChannelEnd, Option<Camera>)> + Send + 'static,
    {
        self.windows.last += 1;
        let (channel, net) = (self.windows.last, self.net_tx.clone());
        let (stop, stopped) = oneshot::channel();
        let (tell, mut told) = mpsc::channel(4);
        let (out, waiting) = mpsc::unbounded_channel();
        let work = work(Line {
            stop: stopped,
            tell,
            out: waiting,
        });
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
            out,
            task,
        }
    }

    fn on_window_news(&mut self, channel: u64, news: News) {
        let mut all = self.windows.all.iter_mut();
        let Some(window) = all.find(|w| w.on_channel(channel)) else {
            return;
        };
        match news {
            News::Taken => {
                window.access = WindowAccess::Free;
                window.set_state(SharedWindowState::Live);
            }
            News::Minimized(false) => window.set_state(SharedWindowState::Live),
            News::Minimized(true) => window.set_state(SharedWindowState::Minimized),
            News::Title(title) => {
                if let Side::Theirs(shown) = &window.side {
                    shown.window.set_title(&title);
                }
                window.title = title;
            }
            News::Input { by, focused, input } if window.is_ours() => {
                let number = window.number;
                self.on_window_input(number, (by, focused), input);
            }
            News::Visit(number) => {
                if let Side::Theirs(shown) = &mut window.side {
                    shown.visit = number;
                    self.clipboard_follow();
                }
            }
            News::Cursor(shape) => {
                if let Side::Theirs(shown) = &window.side {
                    shown.window.set_cursor(shown_shape(shape));
                }
            }
            News::Access(access) => {
                if let Side::Theirs(shown) = &window.side {
                    shown.window.set_access(shown_access(access));
                    window.access = access;
                }
            }
            News::Scale(scale) => {
                if let Side::Theirs(shown) = &window.side {
                    shown.window.set_scale(scale);
                }
            }
            News::GoOn { to, id } if window.is_ours() => {
                let number = window.number;
                self.on_handed_on(number, to, id);
            }
            News::GoOn { .. } => {}
            News::Carry(what) => {
                let (number, peer) = (window.number, window.peer);
                if window.is_ours() {
                    self.on_dragged_in(number, peer, what);
                } else {
                    self.on_dragged_out(peer, what);
                }
            }
            News::Pulled => {
                if let Side::Theirs(shown) = &window.side {
                    shown.window.move_along();
                }
            }
            News::Minimize => {
                if let Side::Theirs(shown) = &window.side {
                    shown.window.minimize();
                }
            }
            News::Input { .. } => {}
        }
    }

    fn on_channel_ended(&mut self, channel: u64, end: ChannelEnd, camera: Option<Camera>) {
        let mut all = self.windows.all.iter();
        let Some(at) = all.position(|w| w.on_channel(channel)) else {
            return;
        };
        self.let_go_of(self.windows.all[at].number);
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
            if let Side::Theirs(here) = &mut window.side {
                here.visit = None;
            }
            return;
        }
        if let (Side::Ours(id, _), ChannelEnd::Said(WindowEnd::SentBack)) = (&window.side, &end) {
            let id = *id;
            self.returns_as(id, Return::OnTop);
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
        let now = self.clock.now_ms();
        let stuck = |w: &&Shared| w.gone_on.is_some_and(|until| now >= until);
        let stuck = self.windows.all.iter().find(stuck).map(|w| w.number);
        if let Some(number) = stuck {
            self.end_window(number);
        }
        self.connect_windows();
        self.tell_scales();
        self.hands_tick();
        for window in &self.windows.all {
            if let (Side::Theirs(here), Link::Up { out, .. }) = (&window.side, &window.link)
                && !here.held.is_empty()
            {
                let _ = out.send(WindowMessage::Input {
                    by: WindowUser::Mine,
                    focused: here.focused,
                    input: WindowInput::Still,
                });
            }
        }
        self.publish_windows();
    }

    pub(super) fn publish_windows(&mut self) {
        self.follow_absences();
        let now: Vec<SharedWindow> = self.windows.all.iter().map(Shared::about).collect();
        if self.view.windows != now {
            self.view.windows = now;
            self.dirty = true;
        }
    }

    /// Ends all of them, and waits a moment until the other PCs know. Once
    /// Yoink is gone, they could only wait for it to come back.
    pub(super) async fn end_windows(&mut self) {
        self.let_go();
        let mut tasks = Vec::new();
        for window in std::mem::take(&mut self.windows.all) {
            let why = window.why();
            if let Link::Up { stop, task, .. } = window.link {
                let _ = stop.send(why);
                tasks.push(task);
            }
        }
        self.follow_absences();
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
        if let Err(why) = self.start_showing(window, peer, false) {
            self.raise_trouble(peer, why);
        }
        self.windows_tick();
    }

    /// The hotkey for windows. It is about the window the user looks at: the
    /// one in front on the PC where his cursor is.
    pub(super) fn send_window_hotkey(&mut self) {
        let ControlPhase::Remote {
            target, session, ..
        } = self.control_phase()
        else {
            self.send_window_in_front(None);
            return self.hands_over();
        };
        let knows = |caps: Capabilities| caps.contains(Capabilities::WINDOWS);
        if self
            .sessions
            .get(&target)
            .is_some_and(|s| knows(s.capabilities))
        {
            self.send_input(target, InputMessage::SendWindow { session }, false);
        } else {
            self.raise_trouble(target, WindowTrouble::OldVersion);
        }
    }

    /// A visitor has pressed it on his own PC.
    pub(super) fn on_send_window(&mut self, peer: DeviceId, session: u32) {
        let control = self.control.as_ref();
        if control.is_some_and(|control| control.in_leg_session(peer) == Some(session)) {
            self.send_window_in_front(Some(peer));
        }
    }

    /// Shows the window in front on another PC: on `to`, or on the one that is
    /// likely meant. One that is shown there comes back, and one from there goes
    /// back.
    fn send_window_in_front(&mut self, to: Option<DeviceId>) {
        let input = self.input.as_ref();
        let shown = input.and_then(|input| input.stage.as_ref()?.in_front());
        if let Some(ShownId(number)) = shown {
            self.end_window(number);
            return self.publish_windows();
        }
        let front = self.catalog().and_then(|windows| windows.in_front());
        let front = front.map(|window| window.id);
        let same = |w: &&Shared| matches!(w.side, Side::Ours(id, _) if Some(id) == front);
        if let Some(number) = self.windows.all.iter().find(same).map(|w| w.number) {
            self.end_window(number);
            return self.publish_windows();
        }
        self.show_on(to.or_else(|| self.window_target()), front);
    }

    fn show_on(&mut self, peer: Option<DeviceId>, window: Option<WindowId>) {
        match (peer, window) {
            (Some(peer), Some(window)) => self.show_window(window, peer),
            (None, _) => self.raise_trouble(None, WindowTrouble::NoOtherPc),
            (peer, None) => self.raise_trouble(peer, WindowTrouble::NothingInFront),
        }
    }

    /// The button for that in Yoink's own window. That is in front itself then, so it is
    /// about the first one behind it.
    pub(super) fn send_active_window(&mut self) {
        let away = |window: WindowId| {
            let mut all = self.windows.all.iter();
            all.any(|w| matches!(w.side, Side::Ours(id, _) if id == window))
        };
        let open = self.catalog().map(|windows| windows.list());
        let mut open = open.unwrap_or_default().into_iter();
        let window = open.find(|w| !w.minimized && !away(w.id)).map(|w| w.id);
        self.show_on(self.window_target(), window);
    }

    /// The PC the last window went to, or the next one to this PC, of those that
    /// are there.
    fn window_target(&self) -> Option<DeviceId> {
        let own = self.identity.as_ref()?.device_id();
        let members = self.room.iter().flat_map(|room| room.roster());
        let there = members.filter(|m| m.online && m.device_id != own);
        let there: Vec<DeviceId> = there.map(|m| m.device_id).collect();
        let next = self.layout.layout().links.iter().filter_map(|link| {
            let ends = [&link.a, &link.b].map(|end| proto_device(end.device));
            match ends {
                [a, b] if a == own => Some(b),
                [a, b] if b == own => Some(a),
                _ => None,
            }
        });
        let mut likely = self.windows.target.into_iter().chain(next);
        let likely = likely.find(|peer| there.contains(peer));
        likely.or_else(|| there.first().copied())
    }

    /// Sees to it that `peer` shows this window. With `pulled` it leaves this PC at
    /// once.
    pub(super) fn start_showing(
        &mut self,
        window: WindowId,
        peer: DeviceId,
        pulled: bool,
    ) -> Result<(), WindowTrouble> {
        self.start_showing_as(window, peer, pulled, rand::random())
    }

    /// The same with this name between the two PCs.
    fn start_showing_as(
        &mut self,
        window: WindowId,
        peer: DeviceId,
        pulled: bool,
        id: u64,
    ) -> Result<(), WindowTrouble> {
        let ours = || self.windows.all.iter().filter(|w| w.is_ours());
        let same = |w: &Shared| matches!(w.side, Side::Ours(id, _) if id == window);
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
            id,
            title: about.title,
            state: SharedWindowState::Connecting,
            access: WindowAccess::Free,
            pulled,
            gone_on: None,
            side: Side::Ours(window, None),
            link: Link::Down {
                until: self.clock.now_ms() + RESUME_MS,
                camera: Some(camera),
            },
        });
        self.windows.target = Some(peer);
        // Two members of a room need not be connected yet.
        self.ensure_peer_link(peer);
        Ok(())
    }

    /// A cursor has pulled window `number`, which is shown here, on to another PC. The one
    /// it is from shows it there under the name `id`, and ends it here.
    pub(super) fn hand_on(&mut self, number: u64, to: DeviceId, id: u64) {
        let until = self.clock.now_ms() + HAND_ON_MS;
        self.tell_window(number, WindowMessage::GoOn { to, id });
        let window = self.windows.all.iter_mut().find(|w| w.number == number);
        if let Some(window) = window {
            window.gone_on = Some(until);
        }
        self.publish_windows();
    }

    /// The PC that shows a window of this one has no part in it any more. If the next
    /// one may not have it, it comes home.
    fn on_handed_on(&mut self, number: u64, to: DeviceId, id: u64) {
        let Some((_, window)) = self.shown_window(number) else {
            return;
        };
        // First of all, as only so many can be shown at a time.
        self.end_window(number);
        let mut roster = self.room.iter().flat_map(|room| room.roster());
        let there = roster.any(|member| member.device_id == to && member.online);
        let shown = if there {
            self.start_showing_as(window, to, true, id)
        } else {
            Err(WindowTrouble::NotAllowed)
        };
        if let Err(why) = shown {
            self.raise_trouble(to, why);
            self.returns_as(window, Return::OnTop);
        }
    }

    pub(super) fn raise_trouble(&mut self, peer: impl Into<Option<DeviceId>>, why: WindowTrouble) {
        let peer = peer.into();
        let id = peer.map(|peer| peer.short_hex());
        tracing::info!(peer = id, ?why, "a window is not shown there");
        let name = peer.and_then(|peer| self.member_name(peer));
        let peer_name = name.unwrap_or_default();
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
            let (peer, ours) = (window.peer, matches!(window.side, Side::Ours(..)));
            let session = self.sessions.get(&peer);
            let caps = session.map_or(Capabilities::default(), |s| s.capabilities);
            let conn = self.links.get(&peer).cloned();
            let conn = conn.filter(|conn| conn.close_reason().is_none());
            // Before both have introduced themselves there are no capabilities.
            let conn = conn.filter(|_| caps != Capabilities::default());
            if conn.is_some() && !ours {
                // It is back, and would have opened a new channel at once.
                *until = (*until).min(now + BACK_MS);
            }
            let why = if conn.is_some() && !caps.contains(Capabilities::WINDOWS) {
                WindowTrouble::OldVersion
            } else if now >= *until {
                WindowTrouble::Unreachable
            } else {
                if let (Some(conn), Side::Ours(id, scale)) = (conn, &mut window.side)
                    && let Some(camera) = camera.take()
                {
                    let knows = caps.contains(Capabilities::SIZE);
                    *scale = self.scale_of(*id, peer).filter(|_| knows);
                    let opening = Opening {
                        id: window.id,
                        title: window.title.clone(),
                        scale: *scale,
                    };
                    window.link = self.open_channel(conn, opening, camera);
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
    fn open_channel(&mut self, conn: PeerConnection, opening: Opening, camera: Camera) -> Link {
        let hello = self.local_hello();
        self.channel(move |line| async move {
            let Some(hello) = hello else {
                return (ChannelEnd::Lost, Some(camera));
            };
            let (end, camera) = show(conn, hello, opening, camera, line).await;
            (end, Some(camera))
        })
    }

    /// How large things are in a window of this PC, and whether `peer` may give it another
    /// size. One that is on its own screen as well keeps the one that its user gave it.
    fn scale_of(&self, window: WindowId, peer: DeviceId) -> Option<WindowScale> {
        let scale = self.catalog()?.scale(window)?;
        let away = self
            .input
            .as_ref()
            .is_some_and(|input| input.away.is_some());
        let leaves = away && self.settings.windows_leave;
        Some(WindowScale {
            sizable: scale.sizable && leaves && self.lets_use(peer),
            ..scale
        })
    }

    /// Says so where that has changed.
    pub(super) fn tell_scales(&mut self) {
        let mut all = std::mem::take(&mut self.windows.all);
        for window in &mut all {
            if let (Side::Ours(id, told @ Some(_)), Link::Up { out, .. }) =
                (&mut window.side, &window.link)
                && let Some(scale) = self.scale_of(*id, window.peer)
                && told.replace(scale) != Some(scale)
            {
                let _ = out.send(about(scale));
            }
        }
        self.windows.all = all;
    }

    /// There is room for this size where window `number` is shown.
    pub(super) fn resize_window(&mut self, number: u64, size: (u16, u16), whole: bool) {
        let Some((peer, window)) = self.shown_window(number) else {
            return;
        };
        let sizable = self.scale_of(window, peer).is_some_and(|s| s.sizable);
        let away = self.input.as_mut().and_then(|input| input.away.as_mut());
        if let Some(away) = away.filter(|_| sizable) {
            away.resize(window, (size.0.into(), size.1.into()), whole);
        }
    }
}

/// What is done in windows on the PC that shows them. The other half is in
/// `hands`.
impl Engine {
    /// The user did this in a window that shows one of another PC. It happens
    /// there.
    pub(super) fn pass_on(&mut self, number: u64, input: ShownInput) {
        let input = match input {
            ShownInput::Beside(PxPoint { x, y }) if !self.knows_of_drags(number) => {
                ShownInput::Event(InputEvent::MouseMove { x, y })
            }
            input => input,
        };
        // This PC's own user, or a visitor?
        let visitor = self.control.as_ref().and_then(|c| c.floor_holder());
        let mut all = self.windows.all.iter_mut();
        let Some(window) = all.find(|w| w.number == number) else {
            return;
        };
        let Side::Theirs(here) = &mut window.side else {
            return;
        };
        match input {
            ShownInput::Focus => here.focused = true,
            ShownInput::Release => here.focused = false,
            ShownInput::Event(_)
            | ShownInput::Beside(_)
            | ShownInput::Restore
            | ShownInput::Size { .. } => {}
        }
        let Some(input) = wire_input(input) else {
            return;
        };
        here.note(&input);
        if let Link::Up { out, .. } = &window.link {
            let by = match visitor {
                None => WindowUser::Mine,
                Some(peer) if peer == window.peer => WindowUser::Yours,
                Some(_) => WindowUser::Other,
            };
            let focused = here.focused;
            let _ = out.send(WindowMessage::Input { by, focused, input });
        }
        let ended = input == WindowInput::Release && here.visit.take().is_some();
        let presses = matches!(
            input,
            WindowInput::Key { down: true, .. } | WindowInput::Button { down: true, .. }
        );
        if presses && visitor.is_none() {
            let (peer, now) = (window.peer, self.clock.now_ms());
            self.clipboard_sync.worked_there(peer, now);
        }
        if ended {
            self.clipboard_follow();
        }
    }

    /// Whether the PC of a window that is shown here knows of files that are dragged out
    /// of its windows and into them.
    fn knows_of_drags(&self, number: u64) -> bool {
        let window = self.windows.all.iter().find(|w| w.number == number);
        window.is_some_and(|window| self.can_pull(window.peer))
    }

    /// Whether any window of another PC is shown here.
    pub(super) fn shows_windows(&self) -> bool {
        self.windows.all.iter().any(|window| !window.is_ours())
    }

    /// The PC of one that is shown here, if it can be used now.
    pub(super) fn usable_here(&self, number: u64) -> Option<DeviceId> {
        let window = self.windows.all.iter().find(|w| w.number == number)?;
        let there = !window.is_ours() && matches!(window.link, Link::Up { .. });
        let never = matches!(
            window.access,
            WindowAccess::WatchOnly | WindowAccess::Locked
        );
        let live = window.state == SharedWindowState::Live;
        (there && live && !never).then_some(window.peer)
    }

    /// Whether a button is held in one of them.
    pub(super) fn is_held_in_picture(&self) -> bool {
        let held = |here: &Here| here.held.iter().any(is_button);
        self.windows.all.iter().any(|w| match &w.side {
            Side::Theirs(here) => held(here),
            Side::Ours(..) => false,
        })
    }

    /// The left button holds something in this one, or no longer: files that were
    /// brought into it.
    pub(super) fn set_held_in_picture(&mut self, number: u64, down: bool) {
        let window = self.windows.all.iter_mut().find(|w| w.number == number);
        if let Some(Side::Theirs(here)) = window.map(|window| &mut window.side) {
            let (button, x, y) = (BUTTON_LEFT, 0, 0);
            here.note(&WindowInput::Button { button, down, x, y });
        }
    }

    /// What is held in one of them goes on beside it, on this PC.
    pub(super) fn take_mouse_from_windows(&mut self) {
        if !self.is_held_in_picture() {
            return;
        }
        let stage = self.input.as_ref().and_then(|input| input.stage.as_ref());
        if let Some(stage) = stage {
            stage.let_go();
        }
        for window in &mut self.windows.all {
            if let Side::Theirs(here) = &mut window.side {
                here.held.retain(|what| !is_button(what));
            }
        }
    }

    /// The PC our own user visits by working in one of its windows, and the
    /// number of the visit.
    pub(super) fn visit_there(&self) -> Option<(DeviceId, u32)> {
        let mut visits = self.windows.all.iter().filter_map(|w| match &w.side {
            Side::Theirs(here) => Some((w.peer, here.visit?)),
            Side::Ours(..) => None,
        });
        visits.next()
    }

    /// The other PC and the window behind a number, while it is shown there.
    pub(super) fn shown_window(&self, number: u64) -> Option<(DeviceId, WindowId)> {
        let window = self.windows.all.iter().find(|w| w.number == number)?;
        match (&window.side, &window.link) {
            (Side::Ours(id, _), Link::Up { .. }) => Some((window.peer, *id)),
            _ => None,
        }
    }

    /// The numbers of those, and where they are shown.
    pub(super) fn windows_shown_there(&self) -> Vec<(u64, DeviceId)> {
        let taken = |w: &&Shared| {
            let there = matches!(
                w.state,
                SharedWindowState::Live | SharedWindowState::Minimized
            );
            w.is_ours() && there
        };
        let all = self.windows.all.iter().filter(taken);
        all.map(|w| (w.number, w.peer)).collect()
    }

    /// The windows of this PC that others show, on which of them, and whether that
    /// one can be reached. One that several show is only there once.
    pub(super) fn windows_there(&self) -> Vec<(WindowId, DeviceId, bool)> {
        let mut there: Vec<(WindowId, DeviceId, bool)> = Vec::new();
        for window in &self.windows.all {
            let reachable = window.state != SharedWindowState::Away;
            match window.side {
                Side::Ours(id, _)
                    if window.pulled || window.state != SharedWindowState::Connecting =>
                {
                    match there.iter_mut().find(|(known, ..)| *known == id) {
                        Some(known) => known.2 |= reachable,
                        None => there.push((id, window.peer, reachable)),
                    }
                }
                _ => {}
            }
        }
        there
    }

    /// The numbers under which a window of this PC is shown, and where.
    pub(super) fn shown_on(&self, id: WindowId) -> Vec<(u64, DeviceId)> {
        let same = |w: &&Shared| matches!(w.side, Side::Ours(own, _) if own == id);
        let all = self.windows.all.iter().filter(same);
        all.map(|w| (w.number, w.peer)).collect()
    }

    /// What this PC and `peer` call a window of this one between them.
    pub(super) fn name_there(&self, id: WindowId, peer: DeviceId) -> Option<u64> {
        let same =
            |w: &&Shared| w.peer == peer && matches!(w.side, Side::Ours(own, _) if own == id);
        self.windows.all.iter().find(same).map(|w| w.id)
    }

    /// The window of this PC that `peer` shows under this name.
    pub(super) fn ours_there(&self, peer: DeviceId, id: u64) -> Option<WindowId> {
        let mut all = self
            .windows
            .all
            .iter()
            .filter(|w| (w.peer, w.id) == (peer, id));
        all.find_map(|w| match w.side {
            Side::Ours(window, _) => Some(window),
            Side::Theirs(_) => None,
        })
    }

    /// The PC that a window here is from, and its name between the two.
    pub(super) fn shown_from(&self, ShownId(number): ShownId) -> Option<(DeviceId, u64)> {
        let mut all = self.windows.all.iter().filter(|w| !w.is_ours());
        let window = all.find(|w| w.number == number)?;
        Some((window.peer, window.id))
    }

    /// The number of the window here that shows the one that `peer` calls this.
    pub(super) fn id_here(&self, peer: DeviceId, id: u64) -> Option<ShownId> {
        let mut all = self.windows.all.iter().filter(|w| !w.is_ours());
        let window = all.find(|w| (w.peer, w.id) == (peer, id))?;
        Some(ShownId(window.number))
    }

    /// The window here that shows the one that `peer` calls this.
    pub(super) fn shown_here(&self, peer: DeviceId, id: u64) -> Option<Arc<dyn ShownWindow>> {
        let mut all = self
            .windows
            .all
            .iter()
            .filter(|w| (w.peer, w.id) == (peer, id));
        all.find_map(|w| match &w.side {
            Side::Theirs(here) => Some(Arc::clone(&here.window)),
            Side::Ours(..) => None,
        })
    }

    /// The numbers under which a window of this PC is shown.
    pub(super) fn numbers_of(&self, id: WindowId) -> Vec<u64> {
        let same = |w: &&Shared| matches!(w.side, Side::Ours(own, _) if own == id);
        let all = self.windows.all.iter().filter(same);
        all.map(|w| w.number).collect()
    }

    /// Says something to the PC that shows window `number`.
    pub(super) fn tell_window(&self, number: u64, msg: WindowMessage) {
        let window = self.windows.all.iter().find(|w| w.number == number);
        if let Some(Link::Up { out, .. }) = window.map(|w| &w.link) {
            let _ = out.send(msg);
        }
    }

    /// Says to it whether the window can be used, if that has changed.
    pub(super) fn tell_access(&mut self, number: u64, access: WindowAccess) {
        let mut all = self.windows.all.iter_mut();
        let window = all.find(|w| w.number == number && w.access != access);
        if let Some(window) = window {
            window.access = access;
            self.tell_window(number, WindowMessage::Access { access });
        }
    }
}

/// In: windows of other PCs.
impl Engine {
    /// A peer wants to show a window here. It may be one that is here already,
    /// after its connection broke.
    fn on_window_asked(
        &mut self,
        peer: DeviceId,
        Opening { id, title, scale }: Opening,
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
        let window = Arc::clone(&window.window);
        window.set_title(&title);
        if let Some(scale) = scale {
            window.set_scale(scale);
        }
        // The cursor that has brought it may be here already.
        self.fill_hand();
        let link =
            self.channel(move |line| async move { (take_in((tx, rx), window, line).await, None) });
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
            access: WindowAccess::Free,
            pulled: false,
            gone_on: None,
            side: Side::Theirs(Here {
                window,
                held: HashSet::new(),
                focused: false,
                visit: None,
            }),
            link: Link::Down {
                until: self.clock.now_ms() + PATIENT_MS,
                camera: None,
            },
        });
        Ok(self.windows.all.len() - 1)
    }
}

/// Of what is held: a button has no virtual key.
fn is_button((_, vk, _): &(u16, u16, bool)) -> bool {
    *vk == 0
}

/// What was done in a window here, for the PC it is from.
fn wire_input(input: ShownInput) -> Option<WindowInput> {
    let place = |n: i32| n.clamp(0, u16::MAX.into()) as u16;
    let turn = |n: i32| n.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
    Some(match input {
        ShownInput::Focus => return None,
        ShownInput::Release => WindowInput::Release,
        ShownInput::Restore => WindowInput::Restore,
        ShownInput::Size {
            width,
            height,
            whole,
        } => {
            let side = |n: u32| n.clamp(1, u16::MAX.into()) as u16;
            WindowInput::Size {
                width: side(width),
                height: side(height),
                whole,
            }
        }
        ShownInput::Beside(PxPoint { x, y }) => WindowInput::Beside {
            x: place(x),
            y: place(y),
        },
        ShownInput::Event(event) => match event {
            InputEvent::MouseMove { x, y } => WindowInput::Move {
                x: place(x),
                y: place(y),
            },
            InputEvent::MouseButton { button, down, x, y } => WindowInput::Button {
                button: button_code(button),
                down,
                x: place(x),
                y: place(y),
            },
            InputEvent::Wheel { dx, dy } => WindowInput::Wheel {
                dx: turn(dx),
                dy: turn(dy),
            },
            InputEvent::Key {
                scan_code,
                vk,
                extended,
                down,
            } => WindowInput::Key {
                scan_code,
                vk,
                extended,
                down,
            },
            InputEvent::MouseDelta { .. } => return None,
        },
    })
}

fn shown_access(access: WindowAccess) -> ShownAccess {
    match access {
        WindowAccess::Free => ShownAccess::Free,
        WindowAccess::InUse => ShownAccess::InUse,
        WindowAccess::WatchOnly => ShownAccess::WatchOnly,
        WindowAccess::Covered => ShownAccess::Covered,
        WindowAccess::Locked => ShownAccess::Locked,
        WindowAccess::Dialog => ShownAccess::Dialog,
    }
}

/// The same cursors on both sides of the wire.
macro_rules! shapes {
    ($($name:ident),*) => {
        pub(super) fn wire_shape(shape: CursorShape) -> WireShape {
            match shape { $(CursorShape::$name => WireShape::$name),* }
        }

        fn shown_shape(shape: WireShape) -> CursorShape {
            match shape { $(WireShape::$name => CursorShape::$name),* }
        }
    };
}
shapes!(
    Arrow, Text, Hand, Wait, ArrowWait, Cross, SizeWe, SizeNs, SizeNwse, SizeNesw, SizeAll, No,
    Help
);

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
