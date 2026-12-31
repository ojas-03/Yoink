//! Ends a drag on this PC and learns which files it was.
//!
//! Windows does not tell an administrator's window about the drags of other
//! programs, but it does hand it files that are dropped there the old way
//! (`WM_DROPFILES`). What else is dropped on it goes nowhere.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_TIMEOUT, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    KillTimer, MSG, MSGFLT_ALLOW, PostThreadMessageW, SMTO_ABORTIFHUNG, SW_HIDE,
    SendMessageTimeoutW, SetTimer, ShowWindow, WM_APP, WM_COPYDATA, WM_DROPFILES, WM_QUIT,
    WM_TIMER,
};
use windows::core::{PCWSTR, Result, w};
use yoink_layout::PxPoint;
use yoink_platform::DragEvent;

use super::{Origin, dragging_thread, lock, show, show_everywhere, unseen_window};
use crate::files::dropped_paths;

const CLASS: PCWSTR = w!("Yoink.DragCatch");
/// Sent to get ready: the thread that drags, and where the cursor is.
const WM_TAKE: u32 = WM_APP;
/// How the list of files gets from one program to another. It has no name in
/// the Windows headers.
pub(super) const WM_COPYGLOBALDATA: u32 = 0x49;
/// How often the end of the drag is looked for.
const CHECK_MS: u32 = 10;
/// After this long, the window only covers the place where the button was
/// released: the user may want to click elsewhere.
const EVERYWHERE: Duration = Duration::from_millis(200);
/// How far it reaches from there, in pixels.
const REACH: i32 = 32;
/// A program that has not ended its drag by now is not going to.
const GIVE_UP: Duration = Duration::from_secs(10);
/// Bound on starting and ending the thread.
const THREAD_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the window may take to appear.
const SHOW_MS: u32 = 100;

/// The window, on a thread of its own.
pub struct Catcher {
    /// As an integer: `HWND` is not `Send`.
    hwnd: isize,
    tid: u32,
    /// Disconnects once the thread has ended.
    exited: Receiver<std::result::Result<(u32, isize), u32>>,
    handle: Option<JoinHandle<()>>,
}

impl Catcher {
    /// `Err` carries the Windows error.
    pub fn new(
        events: async_channel::Sender<DragEvent>,
        origin: Arc<Mutex<Option<Origin>>>,
    ) -> std::result::Result<Self, u32> {
        let (ready, exited) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("yoink-drag-catch".to_string())
            .spawn(move || run(ready, events, origin))
            .map_err(|_| ERROR_TIMEOUT.0)?;
        let (tid, hwnd) = exited
            .recv_timeout(THREAD_TIMEOUT)
            .unwrap_or(Err(ERROR_TIMEOUT.0))?;
        Ok(Self {
            hwnd,
            tid,
            exited,
            handle: Some(handle),
        })
    }

    /// Is there when this returns `true`, for the drag of `thread` to end at
    /// `at`.
    pub fn take(&self, at: PxPoint, thread: u32) -> bool {
        let place = u64::from(at.x as u32) | u64::from(at.y as u32) << 32;
        let (w, l) = (WPARAM(thread as usize), LPARAM(place as isize));
        let mut shown = 0;
        // SAFETY: our own window; a message of ours without pointers.
        unsafe {
            let hwnd = HWND(self.hwnd as _);
            let out = Some(&raw mut shown);
            SendMessageTimeoutW(hwnd, WM_TAKE, w, l, SMTO_ABORTIFHUNG, SHOW_MS, out);
        }
        shown == 1
    }
}

impl Drop for Catcher {
    fn drop(&mut self) {
        // SAFETY: `tid` names our thread, kept unique by the open `handle`; a
        // gone queue fails harmlessly.
        let _ = unsafe { PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
        let exited = matches!(
            self.exited.recv_timeout(THREAD_TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        if exited && let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// The thread's state; only that thread touches it.
struct Catch {
    events: async_channel::Sender<DragEvent>,
    origin: Arc<Mutex<Option<Origin>>>,
    /// Whose drag is being taken, since when, and where it ends.
    taking: Option<(u32, Instant, PxPoint)>,
}

thread_local! {
    /// The window proc runs on the thread that created the window.
    static CATCH: RefCell<Option<Catch>> = const { RefCell::new(None) };
}

fn run(
    ready: Sender<std::result::Result<(u32, isize), u32>>,
    events: async_channel::Sender<DragEvent>,
    origin: Arc<Mutex<Option<Origin>>>,
) {
    let hwnd = match create_window() {
        Ok(hwnd) => hwnd,
        Err(e) => {
            let _ = ready.send(Err(e.code().0 as u32));
            return;
        }
    };
    let state = Catch {
        events,
        origin,
        taking: None,
    };
    CATCH.with(|cell| *cell.borrow_mut() = Some(state));
    // SAFETY: no preconditions.
    let _ = ready.send(Ok((unsafe { GetCurrentThreadId() }, hwnd.0 as isize)));
    let mut msg = MSG::default();
    // SAFETY: `msg` is live; the window belongs to this thread.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
        let _ = DestroyWindow(hwnd);
    }
}

fn create_window() -> Result<HWND> {
    let hwnd = unseen_window(CLASS, Some(wndproc))?;
    // SAFETY: our own window. Programs with fewer rights may send it these,
    // which it only heeds while it takes something.
    unsafe {
        for message in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
            ChangeWindowMessageFilterEx(hwnd, message, MSGFLT_ALLOW, None)?;
        }
        DragAcceptFiles(hwnd, true);
    }
    Ok(hwnd)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let handled = catch_unwind(AssertUnwindSafe(|| {
        CATCH.with(|cell| {
            let mut state = cell.try_borrow_mut().ok()?;
            state.as_mut()?.on_message(hwnd, msg, w, l)
        })
    }));
    if let Ok(Some(result)) = handled {
        return result;
    }
    // SAFETY: the arguments of this call.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

impl Catch {
    fn on_message(&mut self, hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_TAKE => {
                let place = l.0 as u64;
                let at = PxPoint {
                    x: place as u32 as i32,
                    y: (place >> 32) as u32 as i32,
                };
                self.taking = Some((w.0 as u32, Instant::now(), at));
                let shown = show_everywhere(hwnd).is_ok();
                // SAFETY: our own window.
                unsafe { SetTimer(Some(hwnd), 1, CHECK_MS, None) };
                Some(LRESULT(shown.into()))
            }
            WM_DROPFILES => {
                let list = HDROP(w.0 as _);
                // SAFETY: Windows gives this window the list, to free after
                // use.
                let files = unsafe {
                    let files = dropped_paths(list);
                    DragFinish(list);
                    files
                };
                self.done(hwnd, files);
                Some(LRESULT(0))
            }
            WM_TIMER => {
                let (thread, since, at) = self.taking?;
                // Files would have come first: a timer waits for every other
                // message.
                if dragging_thread() != Some(thread) || since.elapsed() > GIVE_UP {
                    self.done(hwnd, Vec::new());
                } else if since.elapsed() > EVERYWHERE {
                    let _ = show(hwnd, at.x - REACH, at.y - REACH, 2 * REACH, 2 * REACH);
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    /// The drag is over, or it was not a drag of files.
    fn done(&mut self, hwnd: HWND, files: Vec<PathBuf>) {
        let Some((thread, ..)) = self.taking.take() else {
            return;
        };
        // SAFETY: our own window.
        unsafe {
            let _ = KillTimer(Some(hwnd), 1);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        if !files.is_empty() {
            *lock(&self.origin) = Some(Origin {
                thread,
                files: files.clone(),
            });
        }
        let _ = self.events.try_send(DragEvent::Taken(files));
    }
}
