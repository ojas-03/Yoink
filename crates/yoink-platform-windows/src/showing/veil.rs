//! Keeps windows out of sight that are on another PC, and all that they open.
//!
//! A menu or a dialog is a window of its own and would show up here. Windows
//! says when a program makes one, before it is on the screen, so it is taken
//! out of sight as well. All of that is done on a thread of its own, as parts of
//! it wait for the program.

use std::cell::RefCell;
use std::ffi::OsString;
use std::os::windows::process::CommandExt as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Threading::{CREATE_NO_WINDOW, GetCurrentThreadId, INFINITE};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZESTART, GA_PARENT, GetAncestor,
    GetDesktopWindow, GetForegroundWindow, GetShellWindow, GetWindowPlacement, GetWindowRect,
    GetWindowThreadProcessId, HWND_TOP, IsWindowVisible, MSG, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, OBJID_WINDOW, PM_REMOVE, PeekMessageW, PostThreadMessageW,
    QS_ALLINPUT, SMTO_ABORTIFHUNG, SW_SHOWMAXIMIZED, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SendMessageTimeoutW, SetWindowPos,
    ShowWindowAsync, WINDOWPLACEMENT, WINEVENT_OUTOFCONTEXT, WM_NULL, WPF_RESTORETOMAXIMIZED,
};
use yoink_platform::{AwayEvent, MouseButton, Return, Used, WindowId};

use super::catalog::can_go_on;
use super::family::{all_windows, belongs, family, may_belong, owner};
use super::home::{self, Place};
use super::stage::lock;
use super::unseen::{self, GONE, USABLE, give_back, hide};
use super::{hold, is_minimized, is_open, reach};
use crate::input::{has_released, is_down};

/// How often it is looked whether all is still out of sight: always, and while
/// something is open.
const LOOK: Duration = Duration::from_millis(250);
const LOOK_OFTEN: Duration = Duration::from_millis(40);
/// The same for a while after something has come. Windows lets menus fade in: it
/// makes them a little more visible every 15 ms, and does not ask us.
const LOOK_NOW: Duration = Duration::from_micros(500);
const YOUNG: Duration = Duration::from_millis(600);
/// How long a new one stays out of sight that may belong to another window of the
/// same program.
const DOUBT: Duration = Duration::from_millis(30);
/// The same while a window is still being pulled over the edge, or lies in a hand.
const LOOK_AT_HAND: Duration = Duration::from_millis(8);
/// How long that may take, and how long one that has come in a hand until Windows
/// moves it.
const PULLED_FOR: Duration = Duration::from_secs(1);
/// How long Windows may take to put a window back that is not moved after all.
const STILL_FOR: Duration = Duration::from_millis(80);
/// How long a window that comes into a hand follows the cursor at most, and how
/// often.
const TRY_FOR: Duration = Duration::from_secs(1);
const FOLLOW: Duration = Duration::from_millis(1);
/// How long a press may take to arrive.
pub const ARRIVES_WITHIN: Duration = Duration::from_millis(12);
/// How long a program may take to give its window another size before it hears of the
/// next one.
const WORKS_FOR: Duration = Duration::from_millis(100);
/// How long Windows may take to give another window the keyboard.
const SETTLED: Duration = Duration::from_millis(30);
/// How long a program may take to hear that a button was released, in milliseconds, and
/// how much later than anything else.
const TAKEN_WITHIN: u32 = 100;
const TAKEN_AFTER: Duration = Duration::from_millis(5);
/// How long the thread may take to begin and to end.
const THREAD_TIMEOUT: Duration = Duration::from_secs(2);

/// Hears what has become of an order.
type Told = Box<dyn FnOnce(bool) + Send>;

/// Windows are integers here, as `HWND` is not `Send`.
enum Order {
    Hide(isize, Told),
    /// With the window that had the keyboard before.
    Used(isize, Used, isize),
    /// There is room for this size where it is shown, and whether that is all of it.
    Size(isize, Wanted),
    /// It goes to where it belongs, still out of sight.
    GoHome(isize, Told),
    GiveBack(isize, Return, Told),
    End,
}

/// The thread, and the way to tell it something. Dropping it gives all windows
/// back.
#[derive(Debug)]
pub struct Veil {
    orders: mpsc::Sender<Order>,
    /// The window that nobody holds any more, though it is on its way into a hand.
    let_go: Arc<AtomicIsize>,
    id: u32,
    ended: Mutex<mpsc::Receiver<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Veil {
    /// Starts the thread. `guard` is the program that gives all windows back when
    /// this one has died, with its arguments.
    pub fn new(guard: Vec<OsString>, events: async_channel::Sender<AwayEvent>) -> Option<Self> {
        let (orders, todo) = mpsc::channel();
        let (ready, begun) = mpsc::channel();
        let (end, ended) = mpsc::channel();
        let let_go = Arc::new(AtomicIsize::new(0));
        let theirs = Arc::clone(&let_go);
        let work = move || {
            let mut msg = MSG::default();
            // SAFETY: a live variable. This makes the queue of the thread, so that
            // nothing that is posted from now on gets lost.
            let id = unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE);
                GetCurrentThreadId()
            };
            let _ = ready.send(id);
            // What the last one has left when it died.
            let left = unseen::give_all_back();
            if left > 0 {
                tracing::warn!(left, "windows were still out of sight and are back");
            }
            Keeper::new(guard, theirs, events).run(&todo);
            let _ = end.send(());
        };
        let thread = std::thread::Builder::new().name("yoink-veil".into());
        let thread = thread.spawn(work).ok()?;
        Some(Self {
            orders,
            let_go,
            id: begun.recv_timeout(THREAD_TIMEOUT).ok()?,
            ended: Mutex::new(ended),
            thread: Some(thread),
        })
    }

    fn tell(&self, order: Order) {
        let _ = self.orders.send(order);
        // SAFETY: a message without a meaning, only to wake the thread.
        let _ = unsafe { PostThreadMessageW(self.id, WM_NULL, WPARAM(0), LPARAM(0)) };
    }

    /// Takes a window out of sight. Says whether that works with this one.
    pub fn hide(&self, hwnd: HWND, told: Told) {
        self.tell(Order::Hide(hwnd.0 as isize, told));
    }

    /// From now on the mouse and the keyboard get to a window as far as whoever uses
    /// it needs them.
    pub fn set_used(&self, hwnd: HWND, how: Used) {
        // SAFETY: a plain query.
        let front = unsafe { GetForegroundWindow() };
        if how == Used::All {
            // At once: a click may be on its way.
            unseen::set_opacity(hwnd, opacity(how));
            // Widgets are always on top too, and must not catch the mouse there.
            unseen::raise(hwnd);
        }
        self.tell(Order::Used(hwnd.0 as isize, how, front.0 as isize));
    }

    /// Gives a window that is away this size, without the edges that nobody sees, and
    /// maximises it if it has the whole screen there. Its program may refuse. When it
    /// comes back it is as before.
    pub fn resize(&self, hwnd: HWND, size: (i32, i32), whole: bool) {
        self.tell(Order::Size(hwnd.0 as isize, (size, whole)));
    }

    /// Moves a window to where it was before it left, and says when that is done.
    pub fn go_home(&self, hwnd: HWND, told: Told) {
        self.tell(Order::GoHome(hwnd.0 as isize, told));
    }

    /// A window that comes back in a hand is not held any more.
    pub fn let_go(&self, hwnd: HWND) {
        self.let_go.store(hwnd.0 as isize, Ordering::SeqCst);
    }

    /// Gives a window back as it was, and says when that is done.
    pub fn give_back(&self, hwnd: HWND, how: Return, told: Told) {
        self.tell(Order::GiveBack(hwnd.0 as isize, how, told));
    }
}

impl Drop for Veil {
    fn drop(&mut self) {
        self.tell(Order::End);
        // One that hangs with a program must not keep Yoink from quitting. The
        // guard does the rest.
        if lock(&self.ended).recv_timeout(THREAD_TIMEOUT).is_ok()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}

/// A second, tiny process that gives all windows back when this one is gone,
/// however that has happened. It waits for the end of its input.
struct Guard(Child);

impl Guard {
    fn start(program: &[OsString]) -> Option<Self> {
        let (program, args) = program.split_first()?;
        let mut command = Command::new(program);
        command.args(args).creation_flags(CREATE_NO_WINDOW.0);
        command.stdin(Stdio::piped()).stdout(Stdio::null());
        command
            .stderr(Stdio::null())
            .spawn()
            .inspect_err(|error| tracing::warn!(%error, "nobody looks after hidden windows"))
            .ok()
            .map(Self)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
    }
}

/// What that process does.
pub fn give_back_when_alone() {
    let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
    unseen::give_all_back();
}

/// A menu, a list or a dialog that is out of sight with its window.
struct Member {
    hwnd: HWND,
    /// It belongs to it. For a new one that may not be known yet.
    sure: bool,
    /// Since when it would be on the screen.
    shown: Option<Instant>,
}

/// The size that a window is to have, and whether that is the whole screen there.
type Wanted = ((i32, i32), bool);

/// A window that is on another PC.
struct Away {
    hwnd: HWND,
    /// What is needed of it over there.
    used: Used,
    /// Who had the keyboard before that.
    before: Option<HWND>,
    /// Menus, lists and dialogs that it has opened.
    members: Vec<Member>,
    /// When the last of those came.
    young: Option<Instant>,
    /// When all of it was looked at last.
    looked: Instant,
    /// When it came to the front. Whether it is still there is only looked at a
    /// little later.
    came: Option<Instant>,
    /// It was minimised when it left.
    was_minimized: bool,
    left: Instant,
    /// Since when nobody moves it any more.
    still: Option<Instant>,
    /// Where it belongs, once that is known: one that was pulled over the edge is
    /// only there when it is not moved any more.
    home: Option<Place>,
    /// How large that one was in the hand.
    pulled: Option<(i32, i32)>,
    /// The size that it is to have over there, and whether its program has heard of that.
    wanted: Option<(Wanted, bool)>,
    /// Since when it has the last one before that to do.
    resized: Option<Instant>,
    /// Hears what its program opens, and whether it is moved or minimised, for as long as
    /// it is away.
    _hooks: [Hook; 3],
}

/// If a button was released just now: waits until the program of the window has taken
/// that. Windows only decides then where it goes, and it would miss a window that the
/// mouse does not get to any more. A program that hangs is not waited for.
fn wait_for_release(hwnd: HWND) {
    if !has_released(TAKEN_WITHIN.into()) {
        return;
    }
    let (none, how) = ((WPARAM(0), LPARAM(0)), SMTO_ABORTIFHUNG);
    // SAFETY: a message without a meaning and without pointers.
    unsafe { SendMessageTimeoutW(hwnd, WM_NULL, none.0, none.1, how, TAKEN_WITHIN, None) };
    // It has taken that first, and only then looks at the mouse.
    std::thread::sleep(TAKEN_AFTER);
}

/// The mouse goes through a window with none at all.
fn opacity(how: Used) -> u8 {
    if how == Used::All { USABLE } else { GONE }
}

impl Away {
    fn opacity(&self) -> u8 {
        opacity(self.used)
    }

    /// Takes what it has opened out of sight too, or may have.
    fn take_in(&mut self, member: HWND) {
        self.young = Some(Instant::now());
        let known = self.members.iter().any(|m| m.hwnd == member);
        if !known && hide(member, self.opacity(), false) {
            self.members.push(Member {
                hwnd: member,
                sure: false,
                shown: None,
            });
        }
    }

    /// Whether it, or something of it, has the keyboard.
    fn has_focus(&self) -> bool {
        // SAFETY: a plain query.
        owner(unsafe { GetForegroundWindow() }) == self.hwnd
    }

    /// Whether it has come to the front, though it is not used from afar.
    fn has_come(&mut self) -> bool {
        let settled = |came: &mut Instant| came.elapsed() >= SETTLED;
        self.came.take_if(settled).is_some() && self.used == Used::No && self.has_focus()
    }

    /// Nobody can see what is typed there, so the keyboard goes back to where it
    /// was, or to the window that lies on top.
    fn pass_focus_on(&mut self) {
        let before = self.before.take().filter(|hwnd| can_go_on(*hwnd));
        if !self.has_focus() {
            return;
        }
        let next = before.or_else(|| all_windows().into_iter().find(|hwnd| can_go_on(*hwnd)));
        // SAFETY: a plain query.
        reach::focus(next.unwrap_or_else(|| unsafe { GetShellWindow() }));
    }

    fn is_young(&self) -> bool {
        self.young.is_some_and(|young| young.elapsed() < YOUNG)
    }

    /// Once nobody moves it any more, it is where it belongs.
    fn look_for_home(&mut self) {
        if self.home.is_some() || is_minimized(self.hwnd) {
            return;
        }
        if self.pulled.is_some() {
            if hold::is_in_loop(self.hwnd) && self.left.elapsed() < PULLED_FOR {
                return;
            }
            // One that has filled the screen does so again a moment later.
            if self.still.get_or_insert_with(Instant::now).elapsed() < STILL_FOR {
                return;
            }
        }
        let Some(size) = self.pulled else {
            self.home = Place::of(self.hwnd);
            return;
        };
        self.home = Place::of_pulled(self.hwnd, size);
        if let Some(home) = &self.home {
            home.resize(self.hwnd, size);
        }
    }

    /// Gives it the size that it is to have, once it is known where it belongs. It has to
    /// be done with one before it gets the next.
    fn give_size(&mut self) {
        let Some((size, false)) = self.wanted.filter(|_| self.home.is_some()) else {
            return;
        };
        let at_work = self
            .resized
            .is_some_and(|since| since.elapsed() < WORKS_FOR);
        if at_work && self.home.is_some_and(|home| !home.has_taken(self.hwnd)) {
            return;
        }
        if let Some(home) = &mut self.home {
            home.give(self.hwnd, size.0, size.1);
        }
        (self.wanted, self.resized) = (Some((size, true)), Some(Instant::now()));
    }

    /// Whether all of it is still out of sight, and if not, it is again.
    fn look_after(&mut self) {
        self.look_for_home();
        self.give_size();
        // Mostly only what has just come matters.
        if !self.is_young() || self.looked.elapsed() > LOOK_OFTEN / 2 {
            self.look_at_all();
        }
        self.look_at_members();
    }

    fn look_at_all(&mut self) {
        self.looked = Instant::now();
        let (hwnd, opacity) = (self.hwnd, self.opacity());
        if !is_open(hwnd) {
            return;
        }
        if is_minimized(hwnd) {
            // It would stop drawing.
            show_quietly(hwnd);
        }
        if unseen::has_come_out(hwnd, opacity, true) {
            hide(hwnd, opacity, true);
        }
        for member in family(hwnd) {
            if !self.members.iter().any(|m| m.hwnd == member) {
                self.take_in(member);
            }
        }
    }

    fn look_at_members(&mut self) {
        let (hwnd, opacity) = (self.hwnd, self.opacity());
        self.members.retain_mut(|member| {
            if !is_there(member.hwnd) {
                return false;
            }
            let shown = is_visible(member.hwnd);
            member.shown = member.shown.filter(|_| shown);
            let since = shown.then(|| *member.shown.get_or_insert_with(Instant::now));
            // While a menu closes its program is done with it already.
            member.sure = member.sure || belongs(member.hwnd, hwnd);
            if !member.sure && since.is_some_and(|since| since.elapsed() > DOUBT) {
                give_back(member.hwnd);
                return false;
            }
            if unseen::has_come_out(member.hwnd, opacity, false) {
                hide(member.hwnd, opacity, false);
            }
            true
        });
    }

    /// How long until the next look.
    fn pause(&self) -> Duration {
        if self.is_young() {
            LOOK_NOW
        } else if self.home.is_none() || matches!(self.wanted, Some((_, false))) {
            LOOK_AT_HAND
        } else if self.came.is_some() {
            SETTLED / 2
        } else if self.members.iter().any(|m| is_visible(m.hwnd)) {
            LOOK_OFTEN
        } else {
            LOOK
        }
    }
}

fn is_visible(hwnd: HWND) -> bool {
    // SAFETY: a plain query.
    unsafe { IsWindowVisible(hwnd) }.as_bool()
}

/// Also while it is hidden: many programs show the same list again and again.
fn is_there(hwnd: HWND) -> bool {
    // SAFETY: a plain query, also about a window that is gone.
    unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(hwnd)) }.as_bool()
}

/// Brings a window back from the taskbar, but neither to the front nor the
/// keyboard to it.
fn show_quietly(hwnd: HWND) {
    let mut place = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: a live variable that says its size, and a plain window call.
    unsafe {
        let _ = GetWindowPlacement(hwnd, &mut place);
        let how = if place.flags.contains(WPF_RESTORETOMAXIMIZED) {
            SW_SHOWMAXIMIZED
        } else {
            SW_SHOWNOACTIVATE
        };
        let _ = ShowWindowAsync(hwnd, how);
    }
}

/// What Windows tells: which event, and about which window.
type News = (u32, isize);

thread_local! {
    /// What has come and was not looked at yet.
    static NEWS: RefCell<Vec<News>> = const { RefCell::new(Vec::new()) };
}

/// Windows tells this thread something, until this is dropped.
struct Hook(HWINEVENTHOOK);

impl Hook {
    /// All that the process does, or with 0 any.
    fn new(first: u32, last: u32, process: u32) -> Self {
        let how = WINEVENT_OUTOFCONTEXT;
        // SAFETY: `heard` is there for as long as the program is.
        Self(unsafe { SetWinEventHook(first, last, None, Some(heard), process, 0, how) })
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        // SAFETY: our own hook, on the thread that made it.
        let _ = unsafe { UnhookWinEvent(self.0) };
    }
}

unsafe extern "system" fn heard(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    // No panic may reach Windows (I5). All else is done later: this may come in
    // the middle of something.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if object == OBJID_WINDOW.0 && child == 0 && !hwnd.is_invalid() {
            NEWS.with(|news| {
                if let Ok(mut news) = news.try_borrow_mut() {
                    news.push((event, hwnd.0 as isize));
                }
            });
        }
    }));
}

/// A window that has come back in a hand.
struct Arrived {
    hwnd: HWND,
    /// Where the hand has hold of it, from its upper left corner.
    held: (i32, i32),
}

/// The work of the thread.
struct Keeper {
    program: Vec<OsString>,
    guard: Option<Guard>,
    away: Vec<Away>,
    /// Those that are let go of have to lie on the screen with all of them.
    arrived: Vec<Arrived>,
    /// It is used already, and only leaves now.
    early: Option<(isize, Used)>,
    /// While any window is away: which one comes to the front.
    front: Option<Hook>,
    let_go: Arc<AtomicIsize>,
    events: async_channel::Sender<AwayEvent>,
}

impl Keeper {
    fn new(
        program: Vec<OsString>,
        let_go: Arc<AtomicIsize>,
        events: async_channel::Sender<AwayEvent>,
    ) -> Self {
        Self {
            program,
            let_go,
            guard: None,
            away: Vec::new(),
            arrived: Vec::new(),
            early: None,
            front: None,
            events,
        }
    }

    fn run(&mut self, orders: &mpsc::Receiver<Order>) {
        loop {
            while let Ok(order) = orders.try_recv() {
                if matches!(order, Order::End) {
                    for away in std::mem::take(&mut self.away) {
                        bring_back(&away, Return::Behind);
                    }
                    return;
                }
                self.follow(order);
            }
            self.wait();
            for (event, hwnd) in NEWS.take() {
                self.on_news(event, HWND(hwnd as _));
            }
            for away in &mut self.away {
                away.look_after();
                if away.has_come() {
                    let id = WindowId(away.hwnd.0 as u64);
                    let _ = self.events.try_send(AwayEvent::InFront(id));
                }
            }
            self.arrived.retain(|one| {
                let (moves, down) = (hold::has_press(one.hwnd), is_down(MouseButton::Left));
                if !moves && down {
                    // Now and then the press gets lost on its way.
                    hold::follow(one.hwnd, one.held);
                } else if !moves {
                    hold::bring_in(one.hwnd);
                }
                moves || down
            });
        }
    }

    /// Until something has come, or it is time for the next look.
    fn wait(&self) {
        let arrived = self.arrived.iter().map(|_| LOOK_AT_HAND);
        let pause = self.away.iter().map(Away::pause).chain(arrived).min();
        if pause == Some(LOOK_NOW) {
            // More exact than what comes below.
            std::thread::sleep(LOOK_NOW);
        }
        let pause = match pause {
            None => INFINITE,
            Some(LOOK_NOW) => 0,
            Some(pause) => pause.as_millis() as u32,
        };
        let mut msg = MSG::default();
        // SAFETY: a live variable; the messages of this thread.
        unsafe {
            MsgWaitForMultipleObjectsEx(None, pause, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
        }
    }

    fn find(&mut self, hwnd: isize) -> Option<&mut Away> {
        self.away.iter_mut().find(|a| a.hwnd.0 as isize == hwnd)
    }

    fn follow(&mut self, order: Order) {
        match order {
            Order::Hide(hwnd, told) => told(self.hide(HWND(hwnd as _))),
            Order::Used(hwnd, how, before) => {
                if how != Used::All {
                    let hwnd = HWND(hwnd as _);
                    wait_for_release(hwnd);
                    unseen::set_opacity(hwnd, opacity(how));
                }
                self.early = (how != Used::No).then_some((hwnd, how));
                if let Some(away) = self.find(hwnd) {
                    let is_new = std::mem::replace(&mut away.used, how) == Used::No;
                    if is_new {
                        let before = Some(HWND(before as _)).filter(|b| owner(*b) != away.hwnd);
                        away.before = before.or(away.before);
                    }
                    away.look_after();
                    if how == Used::No {
                        away.pass_focus_on();
                    }
                }
            }
            Order::Size(hwnd, size) => {
                if let Some(away) = self.find(hwnd) {
                    away.wanted = Some((size, false));
                    away.give_size();
                }
            }
            Order::GoHome(hwnd, told) => {
                if let Some(home) = self.find(hwnd).and_then(|away| away.home) {
                    home.restore(HWND(hwnd as _));
                }
                told(true);
            }
            Order::GiveBack(hwnd, how, told) => {
                let at = self.away.iter().position(|a| a.hwnd.0 as isize == hwnd);
                let away = at.map(|at| self.away.swap_remove(at));
                match (away, how) {
                    (away, Return::InHand(grip)) => {
                        self.bring_into_hand(HWND(hwnd as _), away.as_ref(), grip);
                    }
                    (Some(away), how) => bring_back(&away, how),
                    (None, _) => {}
                }
                if self.away.is_empty() {
                    (self.front, self.guard) = (None, None);
                }
                told(true);
            }
            Order::End => {}
        }
    }

    fn hide(&mut self, hwnd: HWND) -> bool {
        if self.away.iter().any(|a| a.hwnd == hwnd) {
            return true;
        }
        if self.guard.is_none() {
            self.guard = Guard::start(&self.program);
        }
        self.arrived.retain(|one| one.hwnd != hwnd);
        // Whatever was said about its last way home.
        let (this, seq) = (hwnd.0 as isize, Ordering::SeqCst);
        let _ = self.let_go.compare_exchange(this, 0, seq, seq);
        let was_minimized = is_minimized(hwnd);
        let mut whole = RECT::default();
        // SAFETY: a live variable.
        let known = unsafe { GetWindowRect(hwnd, &mut whole) }.is_ok();
        let size = (whole.right - whole.left, whole.bottom - whole.top);
        let pulled = (known && hold::is_in_loop(hwnd)).then_some(size);
        let early = self.early.filter(|(early, _)| *early == hwnd.0 as isize);
        let used = early.map_or(Used::No, |(_, how)| how);
        if self.guard.is_none() || !hide(hwnd, opacity(used), true) {
            return false;
        }
        let mut process = 0;
        // SAFETY: a live variable.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process)) };
        if self.front.is_none() {
            let front = EVENT_SYSTEM_FOREGROUND;
            self.front = Some(Hook::new(front, front, 0));
        }
        let mut away = Away {
            hwnd,
            used,
            before: None,
            members: Vec::new(),
            young: None,
            looked: Instant::now(),
            came: None,
            was_minimized,
            left: Instant::now(),
            still: None,
            home: None,
            pulled,
            wanted: None,
            resized: None,
            _hooks: [
                Hook::new(EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW, process),
                Hook::new(
                    EVENT_SYSTEM_MOVESIZESTART,
                    EVENT_SYSTEM_MOVESIZESTART,
                    process,
                ),
                Hook::new(
                    EVENT_SYSTEM_MINIMIZESTART,
                    EVENT_SYSTEM_MINIMIZESTART,
                    process,
                ),
            ],
        };
        away.look_after();
        if used == Used::No {
            away.pass_focus_on();
        }
        self.away.push(away);
        true
    }

    fn on_news(&mut self, event: u32, hwnd: HWND) {
        if event == EVENT_SYSTEM_FOREGROUND {
            // At this moment Windows may still name the one before.
            let came = owner(hwnd);
            for away in self.away.iter_mut().filter(|a| a.hwnd == came) {
                away.came = Some(Instant::now());
            }
            return;
        }
        if event == EVENT_SYSTEM_MOVESIZESTART {
            let used = |a: &Away| a.hwnd == hwnd && a.used == Used::All;
            if self.away.iter().any(used) && !hold::sizes() {
                let id = WindowId(hwnd.0 as u64);
                let _ = self.events.try_send(AwayEvent::Moved(id));
            }
            return;
        }
        if event == EVENT_SYSTEM_MINIMIZESTART {
            for away in self.away.iter_mut().filter(|a| a.hwnd == hwnd) {
                if away.used == Used::All {
                    let id = WindowId(hwnd.0 as u64);
                    let _ = self.events.try_send(AwayEvent::Minimized(id));
                }
                away.look_at_all();
            }
            return;
        }
        // SAFETY: plain queries. What is part of another window comes with that.
        let on_its_own = unsafe { GetAncestor(hwnd, GA_PARENT) == GetDesktopWindow() };
        if event != EVENT_OBJECT_CREATE && event != EVENT_OBJECT_SHOW || !on_its_own {
            return;
        }
        for away in &mut self.away {
            if may_belong(hwnd, away.hwnd) {
                away.take_in(hwnd);
            }
        }
    }
}

impl Keeper {
    /// Lets a window come up under the cursor, held by its title bar, and follow it
    /// until the button is pressed there: from then on Windows moves it.
    fn bring_into_hand(&mut self, hwnd: HWND, away: Option<&Away>, grip: u16) {
        // As when a window is pulled off the whole screen.
        home::unzoom(hwnd);
        if let Some(home) = away.and_then(|away| away.home.filter(|_| away.wanted.is_some())) {
            home.restore_size(hwnd);
        }
        let bar = hold::title_bar(hwnd, grip);
        let (x, y) = bar.unwrap_or((40, 14));
        let follow = || hold::follow(hwnd, (x, y));
        follow();
        give_back(hwnd);
        for member in away.iter().flat_map(|away| &away.members) {
            give_back(member.hwnd);
        }
        reach::raise(hwnd);
        if bar.is_none() {
            tracing::info!("a window that has come home has nothing to hold it by");
            return hold::bring_in(hwnd);
        }
        follow();
        let id = WindowId(hwnd.0 as u64);
        let _ = self.events.try_send(AwayEvent::InHand(id));
        let since = Instant::now();
        while !is_down(MouseButton::Left) {
            let let_go = self.let_go.swap(0, Ordering::SeqCst) == hwnd.0 as isize;
            if let_go || since.elapsed() > TRY_FOR {
                return hold::bring_in(hwnd);
            }
            follow();
            std::thread::sleep(FOLLOW);
        }
        // From the press on Windows moves it, from where it was then.
        let since = Instant::now();
        while !hold::has_press(hwnd) && since.elapsed() < ARRIVES_WITHIN {
            std::thread::sleep(FOLLOW);
        }
        if !hold::has_press(hwnd) {
            tracing::info!("the press for a window that comes home got lost");
        }
        let held = (x, y);
        self.arrived.push(Arrived { hwnd, held });
    }
}

/// Gives a window back as it was, with all it has opened.
fn bring_back(away: &Away, how: Return) {
    let hwnd = away.hwnd;
    if let Some(home) = away.home {
        home.restore(hwnd);
    }
    // SAFETY: plain window calls.
    unsafe {
        if away.was_minimized && how != Return::InFront {
            let _ = ShowWindowAsync(hwnd, SW_SHOWMINNOACTIVE);
        }
        give_back(hwnd);
        for member in &away.members {
            give_back(member.hwnd);
        }
        let front = GetForegroundWindow();
        let after = match how {
            Return::InFront => return reach::bring_to_front(hwnd, None),
            // It has come back right on top.
            Return::Behind if can_go_on(front) && front != hwnd => front,
            _ => HWND_TOP,
        };
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        let _ = SetWindowPos(hwnd, Some(after), 0, 0, 0, 0, flags);
    }
}
