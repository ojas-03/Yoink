//! Fakes for windows that are shown on another PC: [`FakeWindows`] has those
//! of a PC, [`FakeStage`] shows those of others, and [`FakeAway`] keeps count of
//! those that have left their PC for that.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use yoink_layout::{PxPoint, PxRect};
use yoink_media::{FilmPart, Patch, Picture};
use yoink_platform::{
    AwayEvent, AwayWindows, CursorShape, FilmLook, Hitch, InHand, Look, PATIENCE, Return,
    ShownAccess, ShownEvent, ShownId, ShownInput, ShownState, ShownWindow, Used, WidgetPlace,
    WindowCatalog, WindowFrame, WindowGone, WindowId, WindowInfo, WindowScale, WindowStage,
    WindowView,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug)]
struct Window {
    title: String,
    minimized: bool,
    picture: Picture,
    /// Grows with every change of the picture.
    number: u64,
}

#[derive(Debug, Default)]
struct Desk {
    open: HashMap<WindowId, Window>,
    /// How many pictures were taken.
    taken: u64,
    /// Which window is in front, and how often one was brought there.
    front: Option<WindowId>,
    raised: u32,
    /// From now on none comes to the front.
    stuck: bool,
    /// The upper left corner of all of them, if not [`FakeWindows::AT`].
    corner: Option<PxPoint>,
    hitch: Option<Hitch>,
    cursor: Option<CursorShape>,
    /// This PC can make films, whose parts are as large as this.
    films: Option<usize>,
    moved: Option<InHand<WindowId>>,
    /// How often that was ended.
    stopped: u32,
    /// How often the wheel will not get there yet.
    wheel_late: u32,
    /// If not 100 % and with edges that can be dragged.
    scale: Option<WindowScale>,
}

/// The windows of a made-up PC. `Arc`-shared, so a clone kept by the test
/// scripts the engine's copy.
#[derive(Debug, Clone, Default)]
pub struct FakeWindows(Arc<(Mutex<Desk>, Condvar)>);

impl FakeWindows {
    fn change<T>(&self, change: impl FnOnce(&mut Desk) -> T) -> T {
        let out = change(&mut lock(&self.0.0));
        self.0.1.notify_all();
        out
    }

    /// A program opens a window that looks like this.
    pub fn open(&self, id: u64, title: &str, picture: Picture) -> WindowId {
        let id = WindowId(id);
        let window = Window {
            title: title.to_owned(),
            minimized: false,
            picture,
            number: 1,
        };
        self.change(|desk| desk.open.insert(id, window));
        id
    }

    /// Now it looks like this.
    pub fn paint(&self, id: WindowId, picture: Picture) {
        self.change(|desk| {
            if let Some(window) = desk.open.get_mut(&id) {
                window.picture = picture;
                window.number += 1;
            }
        });
    }

    /// It calls itself something else.
    pub fn rename(&self, id: WindowId, title: &str) {
        self.change(|desk| {
            if let Some(window) = desk.open.get_mut(&id) {
                title.clone_into(&mut window.title);
            }
        });
    }

    /// The next `times` that it is asked for, the wheel does not get to a window yet.
    pub fn set_wheel_late(&self, times: u32) {
        self.change(|desk| desk.wheel_late = times);
    }

    /// How often that will still be so.
    pub fn wheel_late(&self) -> u32 {
        lock(&self.0.0).wheel_late
    }

    /// The user minimises it, or brings it back.
    pub fn minimize(&self, id: WindowId, now: bool) {
        self.change(|desk| {
            if let Some(window) = desk.open.get_mut(&id) {
                window.minimized = now;
            }
        });
    }

    /// The program closes it.
    pub fn close(&self, id: WindowId) {
        self.change(|desk| desk.open.remove(&id));
    }

    /// Something of another program is in front now, and stays there if it is
    /// `stuck`.
    pub fn cover(&self, stuck: bool) {
        self.change(|desk| (desk.front, desk.stuck) = (None, stuck));
    }

    /// From now on they lie here. The mouse only gets to [`FakeWindows::SCREEN`].
    pub fn move_to(&self, corner: PxPoint) {
        self.change(|desk| desk.corner = Some(corner));
    }

    /// Something is not in their pictures from now on.
    pub fn set_hitch(&self, hitch: Option<Hitch>) {
        self.change(|desk| desk.hitch = hitch);
    }

    /// The window that has the keyboard.
    pub fn front(&self) -> Option<WindowId> {
        lock(&self.0.0).front
    }

    /// How often a window was brought to the front.
    pub fn raised(&self) -> u32 {
        lock(&self.0.0).raised
    }

    /// How the cursor looks from now on; `None` when it is hidden.
    pub fn set_cursor(&self, shape: Option<CursorShape>) {
        self.change(|desk| desk.cursor = shape);
    }

    /// From now on this PC can make films, with parts of this size, or not.
    pub fn set_films(&self, bytes: Option<usize>) {
        self.change(|desk| desk.films = bytes);
    }

    /// From now on their screen has this scaling, and they have edges that can be dragged,
    /// or not.
    pub fn set_scale(&self, dpi: u32, sizable: bool) {
        let whole = false;
        let scale = WindowScale {
            dpi,
            sizable,
            whole,
        };
        self.change(|desk| desk.scale = Some(scale));
    }

    /// From now on they are maximised, or no longer.
    pub fn set_whole(&self, whole: bool) {
        self.change(|desk| {
            if let Some(scale) = &mut desk.scale {
                scale.whole = whole;
            }
        });
    }

    /// How many pictures were taken of all windows.
    pub fn taken(&self) -> u64 {
        lock(&self.0.0).taken
    }

    /// The user takes one by its title bar and moves it.
    pub fn drag(&self, window: WindowId, grip: u16) {
        self.change(|desk| desk.moved = Some(InHand { window, grip }));
    }

    /// How often Yoink has ended that.
    pub fn stopped(&self) -> u32 {
        lock(&self.0.0).stopped
    }
}

impl WindowCatalog for FakeWindows {
    fn list(&self) -> Vec<WindowInfo> {
        let desk = lock(&self.0.0);
        let about = |(id, window): (&WindowId, &Window)| WindowInfo {
            id: *id,
            title: window.title.clone(),
            minimized: window.minimized,
        };
        let mut open: Vec<_> = desk.open.iter().map(about).collect();
        // The one in front is the first, as on a real screen.
        open.sort_by_key(|window| Some(window.id) != desk.front);
        open
    }

    fn info(&self, id: WindowId) -> Option<WindowInfo> {
        self.list().into_iter().find(|window| window.id == id)
    }

    fn in_front(&self) -> Option<WindowInfo> {
        let front = lock(&self.0.0).front?;
        self.info(front)
    }

    fn view(&self, id: WindowId) -> Result<Box<dyn WindowView>, WindowGone> {
        if !lock(&self.0.0).open.contains_key(&id) {
            return Err(WindowGone::Closed);
        }
        let windows = self.clone();
        Ok(Box::new(FakeView {
            windows,
            id,
            seen: 0,
            filmed: 0,
            parts: 0,
        }))
    }

    fn frame(&self, id: WindowId) -> Option<WindowFrame> {
        let desk = lock(&self.0.0);
        let window = desk.open.get(&id).filter(|window| !window.minimized)?;
        Some(WindowFrame {
            corner: desk.corner.unwrap_or(Self::AT),
            width: window.picture.width() as i32,
            height: window.picture.height() as i32,
        })
    }

    fn scale(&self, id: WindowId) -> Option<WindowScale> {
        let desk = lock(&self.0.0);
        let usual = WindowScale {
            dpi: 96,
            sizable: true,
            whole: false,
        };
        let there = desk.open.contains_key(&id);
        there.then(|| desk.scale.unwrap_or(usual))
    }

    fn mouse_reaches(&self, id: WindowId, at: PxPoint) -> bool {
        let PxPoint { x, y } = Self::SCREEN;
        (0..x).contains(&at.x) && (0..y).contains(&at.y) && self.keys_reach(id)
    }

    fn wheel_reaches(&self, id: WindowId, at: PxPoint) -> bool {
        let late = self.change(|desk| {
            let late = desk.wheel_late;
            desk.wheel_late = late.saturating_sub(1);
            late > 0
        });
        !late && self.mouse_reaches(id, at)
    }

    fn keys_reach(&self, id: WindowId) -> bool {
        lock(&self.0.0).front == Some(id)
    }

    fn hitch(&self, _id: WindowId) -> Option<Hitch> {
        lock(&self.0.0).hitch
    }

    fn bring_to_front(&self, id: WindowId, click: Option<PxPoint>) {
        self.minimize(id, false);
        self.change(|desk| {
            desk.raised += 1;
            if desk.stuck {
                return;
            }
            desk.front = Some(id);
            if click.is_some_and(|at| at.x >= Self::SCREEN.x || at.y >= Self::SCREEN.y) {
                desk.corner = None;
            }
        });
    }

    fn cursor(&self) -> Option<CursorShape> {
        lock(&self.0.0).cursor
    }

    fn moved(&self) -> Option<InHand<WindowId>> {
        lock(&self.0.0).moved
    }

    fn stop_moving(&self) {
        self.change(|desk| {
            desk.stopped += u32::from(desk.moved.is_some());
            desk.moved = None;
        });
    }
}

impl FakeWindows {
    /// Where the upper left corner of every window is on the screen.
    pub const AT: PxPoint = PxPoint { x: 400, y: 300 };
    /// How large their screen is.
    pub const SCREEN: PxPoint = PxPoint { x: 1_920, y: 1_080 };
}

struct FakeView {
    windows: FakeWindows,
    id: WindowId,
    seen: u64,
    /// The same for films, and how many parts the last one had.
    filmed: u64,
    parts: u8,
}

impl WindowView for FakeView {
    fn next(&mut self, picture: &mut Picture) -> Result<Look, WindowGone> {
        let (desk, news) = &*self.windows.0;
        let end = Instant::now() + PATIENCE;
        let mut desk = lock(desk);
        loop {
            let window = desk.open.get(&self.id).ok_or(WindowGone::Closed)?;
            if !window.minimized && window.number != self.seen {
                self.seen = window.number;
                picture.clone_from(&window.picture);
                desk.taken += 1;
                return Ok(Look::New);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(if window.minimized {
                    Look::Minimized
                } else {
                    Look::Same
                });
            }
            let waited = news.wait_timeout(desk, left);
            desk = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    fn again(&mut self) {
        self.seen = 0;
    }

    fn can_film(&mut self) -> bool {
        lock(&self.windows.0.0).films.is_some()
    }

    /// A part has its number in the film first, then the colour of the first
    /// pixel: enough for pictures of one colour.
    fn next_as_film(&mut self, anew: bool) -> Result<FilmLook, WindowGone> {
        let (seen, mut picture) = (self.seen, Picture::new(1, 1).ok_or(WindowGone::Refused)?);
        let Some(size) = lock(&self.windows.0.0).films else {
            return Ok(FilmLook::No);
        };
        self.seen = self.filmed;
        let look = self.next(&mut picture);
        (self.filmed, self.seen) = (self.seen, seen);
        Ok(match look? {
            Look::New => {
                self.parts = if anew { 0 } else { self.parts.wrapping_add(1) };
                let mut bytes = vec![self.parts];
                bytes.extend(&picture.bytes()[..4]);
                bytes.resize(size.max(5), 0);
                FilmLook::Part(FilmPart {
                    width: picture.width(),
                    height: picture.height(),
                    anew,
                    bytes,
                })
            }
            Look::Same => FilmLook::Same,
            Look::Minimized => FilmLook::Minimized,
        })
    }

    fn title(&self) -> String {
        let desk = lock(&self.windows.0.0);
        let window = desk.open.get(&self.id);
        window
            .map(|window| window.title.clone())
            .unwrap_or_default()
    }
}

/// A window here that shows one of another PC.
#[derive(Debug, Clone)]
pub struct Shown {
    /// Its name here.
    pub id: ShownId,
    /// What it says it is.
    pub title: String,
    /// The PC it says it is from.
    pub from: String,
    /// What it shows; `None` before the first picture.
    pub picture: Option<Picture>,
    /// What it says about that.
    pub state: ShownState,
    /// How many pictures it was given.
    pub pictures: usize,
    /// How many parts of films it was given, and the number of the last one.
    pub films: usize,
    /// It shows a part of a film now, and not an exact picture.
    pub filming: bool,
    part: u8,
    /// What it was painted with, whatever a film has shown since.
    exact: Option<Picture>,
    /// Whether it says that it can be used.
    pub access: ShownAccess,
    /// How the cursor looks over it.
    pub cursor: CursorShape,
    /// What it was told about the screen of its original.
    pub scale: Option<WindowScale>,
    /// It was put into a hand: how large, and where it is held.
    pub hand: Option<((u32, u32), u16)>,
    /// It was let go of before that.
    pub lies_at: Option<PxPoint>,
    /// How often it began to move with the mouse because its original did.
    pub along: u32,
    /// It has left this PC in a hand.
    pub left: bool,
    /// It is in the taskbar.
    pub minimized: bool,
}

#[derive(Debug, Default)]
struct Shows {
    open: Vec<Shown>,
    front: Option<ShownId>,
    /// It cannot show films, or no longer.
    no_films: bool,
    /// The next part of a film is of no use.
    trips: bool,
    /// Painting takes until this is over.
    busy: bool,
    refuses: bool,
    moved: Option<InHand<ShownId>>,
    /// It takes a while until one is in the hand.
    slow_hands: bool,
    /// The cursor is not on its bar.
    beside: bool,
    /// Where the pictures are to be seen on the screen.
    places: Vec<(ShownId, PxRect)>,
    /// How often the mouse was taken from all of them.
    let_go: u32,
}

/// Where windows of other PCs are shown. `Arc`-shared, so a clone kept by the
/// test looks at the engine's copy.
#[derive(Debug, Clone)]
pub struct FakeStage {
    shows: Arc<(Mutex<Shows>, Condvar)>,
    tx: async_channel::Sender<ShownEvent>,
    rx: async_channel::Receiver<ShownEvent>,
}

impl Default for FakeStage {
    fn default() -> Self {
        let (tx, rx) = async_channel::unbounded();
        let shows = Arc::default();
        Self { shows, tx, rx }
    }
}

impl FakeStage {
    /// The windows that are open, the oldest first.
    pub fn open_ones(&self) -> Vec<Shown> {
        lock(&self.shows.0).open.clone()
    }

    /// The user closes one of them. The window itself waits for the engine.
    pub fn close(&self, id: ShownId) {
        let _ = self.tx.try_send(ShownEvent::Closed(id));
    }

    /// From now on films can be shown here, or not.
    pub fn set_films(&self, on: bool) {
        lock(&self.shows.0).no_films = !on;
    }

    /// The graphics card begins anew: nothing is left of what was painted.
    pub fn lose_card(&self) {
        for shown in &mut lock(&self.shows.0).open {
            (shown.exact, shown.picture) = (None, None);
        }
    }

    /// The next part of a film cannot be shown.
    pub fn trip(&self) {
        lock(&self.shows.0).trips = true;
    }

    /// One of them is in front now.
    pub fn set_front(&self, id: Option<ShownId>) {
        lock(&self.shows.0).front = id;
    }

    /// From now on the picture of one is to be seen here, as large as it is.
    pub fn lay(&self, id: ShownId, at: PxRect) {
        let places = &mut lock(&self.shows.0).places;
        places.retain(|(known, _)| *known != id);
        places.push((id, at));
    }

    /// How often the mouse was taken from all of them.
    pub fn lets_go(&self) -> u32 {
        lock(&self.shows.0).let_go
    }

    /// The user does something in one of them.
    pub fn input(&self, id: ShownId, input: ShownInput) {
        let _ = self.tx.try_send(ShownEvent::Input(id, input));
    }

    /// While this is so, painting does not come to an end.
    pub fn set_busy(&self, busy: bool) {
        lock(&self.shows.0).busy = busy;
        self.shows.1.notify_all();
    }

    /// From now on no window can be opened.
    pub fn refuse(&self) {
        lock(&self.shows.0).refuses = true;
    }

    /// The user takes one by its bar and moves it.
    pub fn drag(&self, window: ShownId, grip: u16) {
        lock(&self.shows.0).moved = Some(InHand { window, grip });
    }

    /// From now on it takes until [`Self::hand_over`] that one is in the hand.
    pub fn be_slow(&self) {
        lock(&self.shows.0).slow_hands = true;
    }

    /// From now on the cursor is beside the window that follows it, or on its bar.
    pub fn set_beside(&self, beside: bool) {
        lock(&self.shows.0).beside = beside;
    }

    /// Now it is.
    pub fn hand_over(&self, id: ShownId) {
        let _ = self.tx.try_send(ShownEvent::InHand(id));
    }
}

impl WindowStage for FakeStage {
    fn open(&mut self, id: ShownId, title: &str, from: &str) -> Option<Arc<dyn ShownWindow>> {
        let mut shows = lock(&self.shows.0);
        if shows.refuses {
            return None;
        }
        shows.open.push(Shown {
            id,
            title: title.to_owned(),
            from: from.to_owned(),
            picture: None,
            state: ShownState::Live,
            pictures: 0,
            films: 0,
            filming: false,
            part: 0,
            exact: None,
            access: ShownAccess::Free,
            cursor: CursorShape::Arrow,
            scale: None,
            hand: None,
            lies_at: None,
            along: 0,
            left: false,
            minimized: false,
        });
        let (shows, tx) = (Arc::clone(&self.shows), self.tx.clone());
        Some(Arc::new(FakeShown { shows, tx, id }))
    }

    fn moved(&self) -> Option<InHand<ShownId>> {
        lock(&self.shows.0).moved
    }

    fn is_at_hand(&self, id: ShownId) -> bool {
        let shows = lock(&self.shows.0);
        let held = |shown: &Shown| shown.id == id && shown.hand.is_some();
        !shows.beside && shows.open.iter().any(held)
    }

    fn in_front(&self) -> Option<ShownId> {
        let shows = lock(&self.shows.0);
        let there = |id: &ShownId| shows.open.iter().any(|shown| shown.id == *id);
        shows.front.filter(there)
    }

    fn under(&self, at: PxPoint) -> Option<(ShownId, PxPoint)> {
        let shows = lock(&self.shows.0);
        let there = |id: ShownId| shows.open.iter().any(|shown| shown.id == id);
        let mut places = shows.places.iter().filter(|(id, _)| there(*id));
        let (id, area) = places.find(|(_, area)| {
            (area.left..area.right).contains(&at.x) && (area.top..area.bottom).contains(&at.y)
        })?;
        let (x, y) = (at.x - area.left, at.y - area.top);
        Some((*id, PxPoint { x, y }))
    }

    fn let_go(&self) {
        lock(&self.shows.0).let_go += 1;
    }

    fn events(&self) -> async_channel::Receiver<ShownEvent> {
        self.rx.clone()
    }
}

struct FakeShown {
    shows: Arc<(Mutex<Shows>, Condvar)>,
    tx: async_channel::Sender<ShownEvent>,
    id: ShownId,
}

impl FakeShown {
    fn change(&self, change: impl FnOnce(&mut Shown)) {
        let mut shows = lock(&self.shows.0);
        if let Some(shown) = shows.open.iter_mut().find(|shown| shown.id == self.id) {
            change(shown);
        }
    }
}

impl ShownWindow for FakeShown {
    fn paint(&self, patch: &Patch) -> bool {
        let mut shows = lock(&self.shows.0);
        while shows.busy {
            let waited = self.shows.1.wait(shows);
            shows = waited.unwrap_or_else(PoisonError::into_inner);
        }
        drop(shows);
        // Nobody misses anything in one that is closed.
        let mut done = true;
        self.change(|shown| {
            let before = shown.exact.take();
            let before = before.filter(|old| (old.width(), old.height()) == patch.size());
            let empty = || Picture::new(1, 1).filter(|_| patch.is_whole());
            let Some(mut now) = before.or_else(empty) else {
                done = false;
                return;
            };
            patch.paint_into(&mut now);
            shown.pictures += 1;
            (shown.exact, shown.picture) = (Some(now.clone()), Some(now));
            shown.filming = false;
        });
        done
    }

    fn shows_films(&self) -> bool {
        !lock(&self.shows.0).no_films
    }

    fn play(&self, part: &FilmPart) -> bool {
        let mut shows = lock(&self.shows.0);
        while shows.busy {
            let waited = self.shows.1.wait(shows);
            shows = waited.unwrap_or_else(PoisonError::into_inner);
        }
        if shows.no_films || std::mem::take(&mut shows.trips) {
            return false;
        }
        drop(shows);
        let mut done = false;
        self.change(|shown| {
            let next = shown.part.wrapping_add(1);
            done = part.anew || part.bytes[0] == next;
            if !done {
                return;
            }
            (shown.part, shown.films, shown.filming) = (part.bytes[0], shown.films + 1, true);
            let mut picture = Picture::new(part.width, part.height);
            let pixels = picture.iter_mut().map(Picture::bytes_mut);
            for pixel in pixels.flat_map(|bytes| bytes.as_chunks_mut::<4>().0) {
                pixel.copy_from_slice(&part.bytes[1..5]);
            }
            shown.picture = picture;
        });
        done
    }

    fn size(&self) -> Option<(u32, u32)> {
        let shows = lock(&self.shows.0);
        let shown = shows.open.iter().find(|shown| shown.id == self.id)?;
        let picture = shown.picture.as_ref()?;
        Some((picture.width(), picture.height()))
    }

    fn set_title(&self, title: &str) {
        self.change(|shown| title.clone_into(&mut shown.title));
    }

    fn set_state(&self, state: ShownState) {
        self.change(|shown| shown.state = state);
    }

    fn set_access(&self, access: ShownAccess) {
        self.change(|shown| shown.access = access);
    }

    fn set_cursor(&self, shape: CursorShape) {
        self.change(|shown| shown.cursor = shape);
    }

    fn set_scale(&self, scale: WindowScale) {
        self.change(|shown| shown.scale = Some(scale));
    }

    fn take_in_hand(&self, size: (u32, u32), grip: u16) {
        self.change(|shown| shown.hand = Some((size, grip)));
        if !lock(&self.shows.0).slow_hands {
            let _ = self.tx.try_send(ShownEvent::InHand(self.id));
        }
    }

    fn put_down(&self, size: (u32, u32), grip: u16, at: PxPoint) {
        self.change(|shown| (shown.hand, shown.lies_at) = (Some((size, grip)), Some(at)));
    }

    fn move_along(&self) {
        self.change(|shown| shown.along += 1);
    }

    fn leave_hand(&self) {
        self.change(|shown| shown.left = true);
        lock(&self.shows.0).moved = None;
    }

    fn minimize(&self) {
        self.change(|shown| shown.minimized = true);
    }

    fn close(&self) {
        lock(&self.shows.0).open.retain(|shown| shown.id != self.id);
    }
}

/// A window of a PC that is on another one, and off its own screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gone {
    /// Which.
    pub id: WindowId,
    /// The PC its widget says it is on.
    pub to: String,
    /// Whether its widget says that the PC can be reached.
    pub reachable: bool,
    /// It is used over there.
    pub used: bool,
    /// The mouse gets to it.
    pub mouse: bool,
    /// The size that it was given last while it is there, and whether maximised.
    pub size: Option<((u32, u32), bool)>,
}

#[derive(Debug, Default)]
struct Trips {
    gone: Vec<Gone>,
    returns: Vec<(WindowId, Return)>,
    let_go: Vec<WindowId>,
    placed: Option<WidgetPlace>,
    /// It takes a while until one is out of sight, or in a hand.
    slow: bool,
    /// Those of this PC. One of its other programs gets the keyboard as soon as a
    /// window is not used any more.
    windows: Option<FakeWindows>,
}

/// The windows of a made-up PC that are on another one. `Arc`-shared, so a clone
/// kept by the test looks at the engine's copy.
#[derive(Debug, Clone)]
pub struct FakeAway {
    trips: Arc<Mutex<Trips>>,
    tx: async_channel::Sender<AwayEvent>,
    rx: async_channel::Receiver<AwayEvent>,
}

impl Default for FakeAway {
    fn default() -> Self {
        let (tx, rx) = async_channel::unbounded();
        let trips = Arc::default();
        Self { trips, tx, rx }
    }
}

impl FakeAway {
    /// Those that are away, the first one first.
    pub fn gone(&self) -> Vec<Gone> {
        lock(&self.trips).gone.clone()
    }

    /// All that have come back, and how.
    pub fn returns(&self) -> Vec<(WindowId, Return)> {
        lock(&self.trips).returns.clone()
    }

    /// The user clicks the icon on the widget of one.
    pub fn want(&self, id: WindowId) {
        let _ = self.tx.try_send(AwayEvent::Wanted(id));
    }

    /// Where the engine wants the widgets.
    pub fn placed(&self) -> Option<WidgetPlace> {
        lock(&self.trips).placed
    }

    /// Those that were let go of before they were in the hand.
    pub fn were_let_go(&self) -> Vec<WindowId> {
        lock(&self.trips).let_go.clone()
    }

    /// From now on it takes until [`Self::tell`] that one has left, or is in a hand.
    pub fn be_slow(&self) {
        lock(&self.trips).slow = true;
    }

    /// From now on one of the other programs gets the keyboard as soon as a window
    /// is not used any more. Until then that never happens by itself.
    pub fn give_keyboard_back(&self, windows: &FakeWindows) {
        lock(&self.trips).windows = Some(windows.clone());
    }

    /// Something happens with one of them.
    pub fn tell(&self, event: AwayEvent) {
        let _ = self.tx.try_send(event);
    }

    /// One of them comes to the front, whoever wants that.
    pub fn come_to_front(&self, id: WindowId) {
        lock(&self.trips).set(id, |gone| gone.used = true);
        let _ = self.tx.try_send(AwayEvent::InFront(id));
    }
}

impl Trips {
    fn set(&mut self, id: WindowId, change: impl FnOnce(&mut Gone)) {
        if let Some(gone) = self.gone.iter_mut().find(|gone| gone.id == id) {
            change(gone);
        }
    }
}

impl AwayWindows for FakeAway {
    fn leave(&mut self, id: WindowId, to: &str) {
        let mut trips = lock(&self.trips);
        trips.gone.retain(|gone| gone.id != id);
        trips.gone.push(Gone {
            id,
            to: to.to_owned(),
            reachable: true,
            used: false,
            mouse: false,
            size: None,
        });
        if !trips.slow {
            self.tell(AwayEvent::Left(id));
        }
    }

    fn put_widgets(&mut self, at: WidgetPlace) {
        lock(&self.trips).placed = Some(at);
    }

    fn set_reachable(&mut self, id: WindowId, reachable: bool) {
        lock(&self.trips).set(id, |gone| gone.reachable = reachable);
    }

    fn set_used(&mut self, id: WindowId, how: Used) {
        let mut trips = lock(&self.trips);
        let used = how != Used::No;
        trips.set(id, |gone| {
            (gone.used, gone.mouse) = (used, how == Used::All)
        });
        if let Some(windows) = trips.windows.as_ref().filter(|_| !used) {
            windows.cover(false);
        }
    }

    fn resize(&mut self, id: WindowId, size: (u32, u32), whole: bool) {
        lock(&self.trips).set(id, |gone| gone.size = Some((size, whole)));
    }

    fn come_back(&mut self, id: WindowId, how: Return) {
        let mut trips = lock(&self.trips);
        trips.gone.retain(|gone| gone.id != id);
        trips.returns.push((id, how));
        if matches!(how, Return::InHand(..)) && !trips.slow {
            self.tell(AwayEvent::InHand(id));
        }
    }

    fn is_at_hand(&self, id: WindowId) -> bool {
        let trips = lock(&self.trips);
        let last = trips.returns.iter().rev().find(|(back, _)| *back == id);
        matches!(last, Some((_, Return::InHand(_))))
    }

    fn let_go(&mut self, id: WindowId) {
        lock(&self.trips).let_go.push(id);
    }

    fn events(&self) -> async_channel::Receiver<AwayEvent> {
        self.rx.clone()
    }
}
