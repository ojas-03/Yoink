//! [`AwayWindows`] for Windows: a small widget for each window that is on another
//! PC (phase 7).
//!
//! The window flies into its widget and stays out of sight ([`Veil`]). Windows
//! itself puts a live picture of it into the widget, which costs us nothing. The
//! widget can be dragged anywhere and sticks to an edge of the screen when it
//! is near one. With the mouse over it there is an icon that brings the window
//! back.
//!
//! All of them live on one `yoink-widgets` thread. No window call is made while
//! what the thread knows about them is borrowed: most of them come back to it
//! with a message.

mod edge;
mod look;
mod pile;
mod places;
mod window;

use std::ffi::OsString;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{GetCurrentThreadId, INFINITE};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, PostThreadMessageW, QS_ALLINPUT, WM_NULL,
};
use yoink_platform::{AwayEvent, AwayWindows, Return, Used, WidgetPlace, WindowId};

use super::hold;
use super::veil::Veil;

/// How long the thread may take to begin and to end.
const THREAD_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the names and the shapes of the windows are looked at.
const LOOK: Duration = Duration::from_millis(250);

/// Windows are integers here, as `HWND` is not `Send`.
#[derive(Debug)]
enum Order {
    /// This window leaves for a PC with this name.
    Leave(isize, String),
    /// Whether it is out of sight now.
    Hidden(isize, bool),
    /// The widgets go there.
    Put(WidgetPlace),
    /// Whether that PC can be reached.
    Reachable(isize, bool),
    /// There is room for this size where it is shown, and whether that is all of it.
    Size(isize, (u32, u32), bool),
    /// It comes back.
    ComeBack(isize, Return),
    /// It is where it was before it left, though nobody sees it yet.
    AtHome(isize, Return),
    /// It is to be seen again.
    Shown(isize),
    End,
}

/// The way to tell the thread something.
#[derive(Debug, Clone)]
struct Line {
    orders: mpsc::Sender<Order>,
    thread: u32,
}

impl Line {
    fn tell(&self, order: Order) {
        let _ = self.orders.send(order);
        // SAFETY: a message without a meaning, only to wake the thread.
        let _ = unsafe { PostThreadMessageW(self.thread, WM_NULL, WPARAM(0), LPARAM(0)) };
    }
}

/// What the thread works with.
struct Tools {
    veil: Arc<Veil>,
    line: Line,
    events: async_channel::Sender<AwayEvent>,
}

/// The Win32 [`AwayWindows`]. Dropping it brings all windows back.
pub struct WinAwayWindows {
    veil: Arc<Veil>,
    line: Line,
    ended: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
    events: async_channel::Receiver<AwayEvent>,
}

impl WinAwayWindows {
    /// Starts the threads. `None` when Windows does not let them. `guard` is the
    /// program that calls [`give_back_when_alone`](super::give_back_when_alone),
    /// with its arguments.
    pub fn new(guard: Vec<OsString>) -> Option<Self> {
        let (tx, events) = async_channel::unbounded();
        let veil = Arc::new(Veil::new(guard, tx.clone())?);
        let (orders, todo) = mpsc::channel();
        let (ready, begun) = mpsc::channel();
        let (end, ended) = mpsc::channel();
        let theirs = Arc::clone(&veil);
        let work = move || {
            let mut msg = MSG::default();
            // SAFETY: a live variable. This makes the queue of the thread, so that
            // nothing that is posted from now on gets lost.
            let thread = unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE);
                GetCurrentThreadId()
            };
            let line = Line { orders, thread };
            let _ = ready.send(line.clone());
            if let Err(error) = window::prepare() {
                tracing::warn!(%error, "windows that are on another PC have no widgets");
                return;
            }
            let tools = Tools {
                veil: theirs,
                line,
                events: tx,
            };
            run(&todo, &tools);
            window::close_all();
            let _ = end.send(());
        };
        let thread = std::thread::Builder::new().name("yoink-widgets".into());
        let thread = thread.spawn(work).ok()?;
        Some(Self {
            veil,
            line: begun.recv_timeout(THREAD_TIMEOUT).ok()?,
            ended,
            thread: Some(thread),
            events,
        })
    }
}

fn run(todo: &mpsc::Receiver<Order>, tools: &Tools) {
    let mut looked = Instant::now();
    loop {
        while let Ok(order) = todo.try_recv() {
            if matches!(order, Order::End) {
                return;
            }
            window::follow(order, tools);
        }
        let moving = window::step(tools);
        window::look_at_mouse();
        if !moving && looked.elapsed() >= LOOK {
            window::look_again();
            looked = Instant::now();
        }
        let pause = match window::pause() {
            // Whoever moves has waited for the screen already.
            _ if moving => 0,
            Some(pause) => pause.as_millis() as u32,
            None => INFINITE,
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
}

impl AwayWindows for WinAwayWindows {
    fn leave(&mut self, id: WindowId, to: &str) {
        self.line.tell(Order::Leave(id.0 as isize, to.to_owned()));
    }

    fn put_widgets(&mut self, at: WidgetPlace) {
        self.line.tell(Order::Put(at));
    }

    fn set_reachable(&mut self, id: WindowId, reachable: bool) {
        self.line.tell(Order::Reachable(id.0 as isize, reachable));
    }

    fn set_used(&mut self, id: WindowId, how: Used) {
        self.veil.set_used(HWND(id.0 as _), how);
    }

    fn resize(&mut self, id: WindowId, size: (u32, u32), whole: bool) {
        // It may only just be about to leave.
        self.line.tell(Order::Size(id.0 as isize, size, whole));
    }

    fn come_back(&mut self, id: WindowId, how: Return) {
        self.line.tell(Order::ComeBack(id.0 as isize, how));
    }

    fn is_at_hand(&self, id: WindowId) -> bool {
        hold::is_under_cursor(HWND(id.0 as _))
    }

    fn let_go(&mut self, id: WindowId) {
        self.veil.let_go(HWND(id.0 as _));
    }

    fn events(&self) -> async_channel::Receiver<AwayEvent> {
        self.events.clone()
    }
}

impl std::fmt::Debug for WinAwayWindows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinAwayWindows").finish_non_exhaustive()
    }
}

impl Drop for WinAwayWindows {
    fn drop(&mut self) {
        self.line.tell(Order::End);
        // A thread that hangs must not keep Yoink from quitting. What is out of
        // sight comes back with the veil, or with the guard at the latest.
        if self.ended.recv_timeout(THREAD_TIMEOUT).is_ok()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}
