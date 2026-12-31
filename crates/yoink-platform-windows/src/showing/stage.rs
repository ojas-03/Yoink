//! [`WindowStage`] for Windows: windows here that show those of other PCs.
//!
//! They are plain windows with a slim bar of their own instead of the usual
//! one: the picture brings the bar of the window over there along. All of them
//! live on one `yoink-stage` thread. What they are to say lies in a shared
//! state that this thread reads again when it is told to, and pictures go to
//! the graphics card from the thread that brings them.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, PostMessageW, SC_MINIMIZE, SMTO_ABORTIFHUNG,
    SendMessageTimeoutW, WM_APP, WM_SYSCOMMAND, WindowFromPoint,
};
use windows::core::Result;
use yoink_layout::PxPoint;
use yoink_media::{FilmPart, Patch};
use yoink_platform::{
    CursorShape, InHand, ShownAccess, ShownEvent, ShownId, ShownState, ShownWindow, WindowScale,
    WindowStage,
};

use super::film;
use super::hold;
use super::pane;
use super::surface::Surface;
use super::touch;

/// To the hidden window of the thread: there is another window to open.
pub(super) const WM_OPEN: u32 = WM_APP + 1;
/// To the hidden window of the thread: what is held in one of them goes on beside it.
pub(super) const WM_LET_GO: u32 = WM_APP + 5;
/// To the hidden window of the thread: end.
pub(super) const WM_END: u32 = WM_APP + 2;
/// To a window: read again what it is to say.
pub(super) const WM_NEWS: u32 = WM_APP + 3;
/// To a window: the mouse is to do something with it.
pub(super) const WM_HOLD: u32 = WM_APP + 4;
/// To a window: something is painted in it, after nothing was for a while.
pub(super) const WM_BUSY: u32 = WM_APP + 6;
/// How long the thread may take to let go of the mouse.
const LET_GO_MS: u32 = 100;
/// How long the thread may take to begin and to end.
const THREAD_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a graphics card may take until it works again, and how long it is
/// left alone in between.
pub(super) const CARD_TIMEOUT: Duration = Duration::from_secs(5);
const CARD_PAUSE: Duration = Duration::from_millis(100);

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a window is to say and show, last write wins.
#[derive(Debug, Clone)]
pub(super) struct Said {
    pub title: String,
    pub state: ShownState,
    /// The size of the pictures; `None` before the first one.
    pub size: Option<(u32, u32)>,
    /// Whether it can be used.
    pub access: ShownAccess,
    /// How the cursor looks over the picture.
    pub cursor: CursorShape,
    /// How large things are in the picture, if that is known.
    pub scale: Option<WindowScale>,
    pub closed: bool,
}

/// What the mouse does with a window, apart from what its user does by himself.
#[derive(Debug, Clone, Copy)]
pub(super) enum Hold {
    /// It comes into the hand, held here along its upper edge. As long as there is
    /// no picture it is as large as one of this size.
    Take((u32, u32), u16),
    /// It was let go of before that, at this place.
    Put((u32, u32), u16, POINT),
    /// It moves with the mouse, which has hold of it somewhere else.
    Along,
    /// It is not here any more.
    Leave,
}

/// Where a window is in its life. The numbers are window handles, which are not
/// `Send`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Life {
    Opening,
    /// The window itself, and the part of it with the picture.
    Open(isize, isize),
    Gone,
}

/// One window, as both threads see it.
pub(super) struct Shared {
    pub id: ShownId,
    /// The PC it is from.
    pub from: String,
    pub said: Mutex<Said>,
    life: Mutex<Life>,
    /// Says that `life` has changed.
    born: Condvar,
    surface: Mutex<Option<Surface>>,
    /// The size of the pictures that the window was laid out for last.
    pub laid: Mutex<Option<(u32, u32)>>,
    /// Something was painted since it was looked last.
    busy: AtomicBool,
    /// What the window has not done yet, the first one first.
    pub holds: Mutex<VecDeque<Hold>>,
    pub events: async_channel::Sender<ShownEvent>,
}

impl Shared {
    pub(super) fn set_life(&self, life: Life) {
        *lock(&self.life) = life;
        self.born.notify_all();
    }

    /// The window and the part of it with the picture, once it is there.
    fn handles(&self) -> Option<(isize, isize)> {
        let life = lock(&self.life);
        let opening = |life: &mut Life| *life == Life::Opening;
        let waited = self.born.wait_timeout_while(life, THREAD_TIMEOUT, opening);
        match *waited.unwrap_or_else(PoisonError::into_inner).0 {
            Life::Open(window, content) => Some((window, content)),
            Life::Opening | Life::Gone => None,
        }
    }

    /// Puts the last picture on the screen, as large as the window is now. For its own
    /// thread, which does not wait: `false` when somebody else is at it.
    pub(super) fn redraw(&self) -> bool {
        let mut surface = match self.surface.try_lock() {
            Ok(surface) => surface,
            Err(TryLockError::Poisoned(surface)) => surface.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        if let Some(Err(error)) = surface.as_mut().map(Surface::show) {
            tracing::info!(%error, "a picture could not be shown");
            *surface = None;
        }
        true
    }

    /// Asked now and then: lets the graphics card rest once nothing is painted any more.
    /// Gives whether something was since the last time.
    pub(super) fn is_busy(&self) -> bool {
        let busy = self.busy.swap(false, Ordering::Relaxed);
        if !busy
            && let Ok(surface) = self.surface.try_lock()
            && let Some(surface) = &*surface
        {
            surface.rest();
        }
        busy
    }

    /// Changes what the window is to say.
    fn say(&self, change: impl FnOnce(&mut Said)) {
        change(&mut lock(&self.said));
        // One that is still opening reads it when it is there.
        if let Life::Open(window, _) = *lock(&self.life) {
            post(window, WM_NEWS);
        }
    }

    fn hold(&self, how: Hold) {
        lock(&self.holds).push_back(how);
        // As above.
        if let Life::Open(window, _) = *lock(&self.life) {
            post(window, WM_HOLD);
        }
    }
}

fn post(window: isize, message: u32) {
    // SAFETY: a message without pointers. A window that is gone does not get it.
    let _ = unsafe { PostMessageW(Some(HWND(window as _)), message, WPARAM(0), LPARAM(0)) };
}

/// The caller's end of a window.
pub(super) struct Shown(Arc<Shared>);

#[cfg(test)]
impl Shown {
    /// As if the driver of the graphics card had begun anew.
    pub(super) fn lose_card(&self) {
        *lock(&self.0.surface) = None;
    }
}

impl Shown {
    /// Does something with the graphics card. That can be gone from one picture to the
    /// next; then it is waited for this long, and what was there before is lost. `None`
    /// when the window is closed, so that nobody misses anything.
    fn on_card(
        &self,
        patience: Duration,
        mut work: impl FnMut(&mut Surface) -> Result<bool>,
    ) -> Option<bool> {
        let (window, content) = self.0.handles()?;
        if !self.0.busy.swap(true, Ordering::Relaxed) {
            post(window, WM_BUSY);
        }
        let mut surface = lock(&self.0.surface);
        let begun = Instant::now();
        loop {
            let done = match &mut *surface {
                Some(surface) => work(surface),
                none => Surface::new(HWND(content as _)).and_then(|new| work(none.insert(new))),
            };
            let error = match done {
                Ok(done) => return Some(done),
                Err(error) => error,
            };
            *surface = None;
            if *lock(&self.0.life) == Life::Gone {
                return None;
            }
            if begun.elapsed() >= patience {
                tracing::info!(%error, "a picture could not be shown");
                return Some(false);
            }
            tracing::info!(%error, "the graphics card begins anew");
            std::thread::sleep(CARD_PAUSE);
        }
    }

    /// The last picture has this size. It goes to the screen at once if the window was
    /// made for that. Otherwise the thread of the window does both.
    fn shows(&self, size: (u32, u32)) -> bool {
        let new = lock(&self.0.said).size != Some(size);
        if new || *lock(&self.0.laid) != Some(size) {
            self.0.say(|said| said.size = Some(size));
            return true;
        }
        let mut surface = lock(&self.0.surface);
        // It may have got another size while this was at it.
        while let Some(shown) = &mut *surface {
            if let Err(error) = shown.show() {
                tracing::info!(%error, "a picture could not be shown");
                *surface = None;
                return *lock(&self.0.life) == Life::Gone;
            }
            if !shown.is_stale() {
                break;
            }
        }
        true
    }
}

impl ShownWindow for Shown {
    fn paint(&self, patch: &Patch) -> bool {
        let taken = self.on_card(CARD_TIMEOUT, |surface| surface.take(patch));
        match taken {
            Some(true) => self.shows(patch.size()),
            Some(false) => false,
            None => true,
        }
    }

    fn shows_films(&self) -> bool {
        film::can_play()
    }

    fn play(&self, part: &FilmPart) -> bool {
        let played = self.on_card(Duration::ZERO, |surface| surface.play(part).map(|()| true));
        played.is_none_or(|played| played && self.shows((part.width, part.height)))
    }

    fn size(&self) -> Option<(u32, u32)> {
        lock(&self.0.said).size
    }

    fn set_title(&self, title: &str) {
        self.0.say(|said| title.clone_into(&mut said.title));
    }

    fn set_state(&self, state: ShownState) {
        self.0.say(|said| said.state = state);
    }

    fn set_access(&self, access: ShownAccess) {
        self.0.say(|said| said.access = access);
    }

    fn set_cursor(&self, shape: CursorShape) {
        self.0.say(|said| said.cursor = shape);
    }

    fn set_scale(&self, scale: WindowScale) {
        self.0.say(|said| said.scale = Some(scale));
    }

    fn take_in_hand(&self, size: (u32, u32), grip: u16) {
        self.0.hold(Hold::Take(size, grip));
    }

    fn put_down(&self, size: (u32, u32), grip: u16, PxPoint { x, y }: PxPoint) {
        self.0.hold(Hold::Put(size, grip, POINT { x, y }));
    }

    fn move_along(&self) {
        self.0.hold(Hold::Along);
    }

    fn leave_hand(&self) {
        self.0.hold(Hold::Leave);
    }

    fn minimize(&self) {
        if let Life::Open(whole, _) = *lock(&self.0.life) {
            let (hwnd, how) = (HWND(whole as _), WPARAM(SC_MINIMIZE as usize));
            // SAFETY: a message without pointers, to a window that may be gone.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_SYSCOMMAND, how, LPARAM(0)) };
        }
    }

    fn close(&self) {
        self.0.say(|said| said.closed = true);
    }
}

/// The Win32 [`WindowStage`]. Dropping it closes all of its windows.
pub struct WinWindowStage {
    /// The hidden window of the thread.
    control: isize,
    thread: Option<JoinHandle<()>>,
    ended: mpsc::Receiver<()>,
    to_open: Arc<Mutex<VecDeque<Arc<Shared>>>>,
    /// All that were opened and may still be there.
    opened: Mutex<Vec<Weak<Shared>>>,
    tx: async_channel::Sender<ShownEvent>,
    rx: async_channel::Receiver<ShownEvent>,
}

impl WinWindowStage {
    /// Starts the thread. `None` when Windows does not let it.
    pub fn new() -> Option<Self> {
        let to_open = Arc::<Mutex<VecDeque<Arc<Shared>>>>::default();
        let (theirs, (ready, begun)) = (Arc::clone(&to_open), mpsc::channel());
        let (end, ended) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("yoink-stage".into())
            .spawn(move || {
                pane::run(&theirs, &ready);
                let _ = end.send(());
            })
            .ok()?;
        let control = begun.recv_timeout(THREAD_TIMEOUT).ok()??;
        let (tx, rx) = async_channel::unbounded();
        Some(Self {
            control,
            thread: Some(thread),
            ended,
            to_open,
            opened: Mutex::default(),
            tx,
            rx,
        })
    }
}

impl WinWindowStage {
    /// The window with this name, once it is there.
    fn handle(&self, id: ShownId) -> Option<HWND> {
        let opened = lock(&self.opened);
        let mut opened = opened.iter().filter_map(Weak::upgrade);
        let life = opened
            .find(|shared| shared.id == id)
            .map(|shared| *lock(&shared.life));
        match life? {
            Life::Open(window, _) => Some(HWND(window as _)),
            Life::Opening | Life::Gone => None,
        }
    }

    pub(super) fn add(&self, id: ShownId, title: &str, from: &str) -> Shown {
        let shared = Arc::new(Shared {
            id,
            from: from.to_owned(),
            said: Mutex::new(Said {
                title: title.to_owned(),
                state: ShownState::Live,
                size: None,
                access: ShownAccess::Free,
                cursor: CursorShape::Arrow,
                scale: None,
                closed: false,
            }),
            life: Mutex::new(Life::Opening),
            born: Condvar::new(),
            surface: Mutex::new(None),
            laid: Mutex::new(None),
            busy: AtomicBool::new(false),
            holds: Mutex::default(),
            events: self.tx.clone(),
        });
        lock(&self.to_open).push_back(Arc::clone(&shared));
        let mut opened = lock(&self.opened);
        opened.retain(|shared| shared.strong_count() > 0);
        opened.push(Arc::downgrade(&shared));
        drop(opened);
        post(self.control, WM_OPEN);
        Shown(shared)
    }
}

impl WindowStage for WinWindowStage {
    fn open(&mut self, id: ShownId, title: &str, from: &str) -> Option<Arc<dyn ShownWindow>> {
        Some(Arc::new(self.add(id, title, from)))
    }

    fn in_front(&self) -> Option<ShownId> {
        // SAFETY: a plain query.
        let front = unsafe { GetForegroundWindow() }.0 as isize;
        let opened = lock(&self.opened);
        let mut opened = opened.iter().filter_map(Weak::upgrade);
        let is_front = |shared: &Arc<Shared>| matches!(*lock(&shared.life), Life::Open(window, _) if window == front);
        opened.find(is_front).map(|shared| shared.id)
    }

    fn moved(&self) -> Option<InHand<ShownId>> {
        // SAFETY: a plain query.
        let thread = unsafe { GetWindowThreadProcessId(HWND(self.control as _), None) };
        let (hwnd, grip) = hold::moved(thread).filter(|_| thread != 0)?;
        let hwnd = hwnd.0 as isize;
        let opened = lock(&self.opened);
        let mut opened = opened.iter().filter_map(Weak::upgrade);
        let is_it = |shared: &Arc<Shared>| matches!(*lock(&shared.life), Life::Open(window, _) if window == hwnd);
        let window = opened.find(is_it)?.id;
        Some(InHand { window, grip })
    }

    fn is_at_hand(&self, id: ShownId) -> bool {
        self.handle(id).is_some_and(hold::is_under_cursor)
    }

    fn under(&self, at: PxPoint) -> Option<(ShownId, PxPoint)> {
        let mut at = POINT { x: at.x, y: at.y };
        // SAFETY: a plain query.
        let hwnd = unsafe { WindowFromPoint(at) };
        let opened = lock(&self.opened);
        let mut opened = opened.iter().filter_map(Weak::upgrade);
        let this = hwnd.0 as isize;
        let is_it = |shared: &Arc<Shared>| matches!(*lock(&shared.life), Life::Open(_, content) if content == this);
        let shared = opened.find(is_it)?;
        let size = lock(&shared.said).size?;
        // SAFETY: a live variable.
        let _ = unsafe { ScreenToClient(hwnd, &mut at) };
        let (x, y) = touch::place_in(hwnd, size, at)?;
        Some((shared.id, PxPoint { x, y }))
    }

    fn let_go(&self) {
        let (hwnd, how) = (HWND(self.control as _), SMTO_ABORTIFHUNG);
        // SAFETY: a message without pointers. A thread that hangs is not waited for.
        unsafe {
            SendMessageTimeoutW(hwnd, WM_LET_GO, WPARAM(0), LPARAM(0), how, LET_GO_MS, None);
        }
    }

    fn events(&self) -> async_channel::Receiver<ShownEvent> {
        self.rx.clone()
    }
}

impl std::fmt::Debug for WinWindowStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinWindowStage").finish_non_exhaustive()
    }
}

impl Drop for WinWindowStage {
    fn drop(&mut self) {
        post(self.control, WM_END);
        // A thread that hangs must not keep Yoink from quitting.
        if self.ended.recv_timeout(THREAD_TIMEOUT).is_ok()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}
