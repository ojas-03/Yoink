//! Lets a drag go on here: from a window nobody sees, with a press of the
//! button that belongs to Yoink.
//!
//! Windows drags on the thread that starts it, until the files are dropped and
//! often until the program there has all of them. So each drag has a thread
//! of its own, which stays for as long as a program has the files' data
//! object.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HWND, LPARAM, LRESULT, POINT,
    S_OK, WPARAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropSource, IDropSource_Impl,
    OleInitialize, OleUninitialize,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::SetCapture;
use windows::Win32::UI::Shell::CFSTR_PREFERREDDROPEFFECT;
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, DispatchMessageW, GUITHREADINFO, GetCursorPos, GetGUIThreadInfo,
    GetMessageW, GetWindowThreadProcessId, IDC_NO, LoadCursorW, MA_NOACTIVATE, MSG,
    MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, PostMessageW,
    QS_ALLINPUT, SW_HIDE, SetCursor, SetTimer, ShowWindow, WM_LBUTTONDOWN, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WindowFromPoint,
};
use windows::core::{BOOL, HRESULT, PCWSTR, Result, implement, w};
use yoink_layout::PxPoint;
use yoink_platform::{ClipboardFiles, DragEvent, MouseButton};

use super::{show_everywhere, unseen_window};
use crate::files::{drag_object, drop_list};
use crate::input::{is_down, left_button, move_cursor};

const CLASS: PCWSTR = w!("Yoink.DragCarry");
/// How long the press may take to arrive, and how often it is tried. The
/// window is in everybody's way meanwhile.
const PRESS: Duration = Duration::from_millis(250);
const PRESS_TRIES: u32 = 2;
/// How often it is looked at in between whether the window is above all others.
const LOOK: Duration = Duration::from_millis(2);
/// A program may not know yet whether it takes files that have come in less long ago
/// than this. How long it is given after the button went up, with which pauses, and
/// how far the cursor may move meanwhile.
const NEW: Duration = Duration::from_millis(700);
const ANSWER: Duration = Duration::from_millis(400);
const ANSWER_PAUSE: Duration = Duration::from_millis(5);
const STAYS_PX: i32 = 12;
/// How often it is checked whether a program still has the files.
const CHECK_MS: u32 = 500;

/// A drag that goes on here.
pub struct Carried {
    pub number: u64,
    cancelled: AtomicBool,
    /// Files on this PC have been added while the drag was under way.
    renew: AtomicBool,
    /// The thread it runs on, 0 before it has begun.
    thread: AtomicU32,
    /// The list of the files on this PC, once there is one. The data object
    /// holds it too.
    real: Arc<OnceLock<Vec<u8>>>,
    /// The thread whose window the files were dragged out of, if they are
    /// back on their own PC.
    origin: Option<u32>,
}

impl Carried {
    pub fn start(
        number: u64,
        files: ClipboardFiles,
        origin: Option<u32>,
        events: async_channel::Sender<DragEvent>,
    ) -> Arc<Self> {
        let carried = Arc::new(Self {
            number,
            cancelled: AtomicBool::new(false),
            renew: AtomicBool::new(false),
            thread: AtomicU32::new(0),
            real: Arc::default(),
            origin,
        });
        let own = Arc::clone(&carried);
        let spawned = thread::Builder::new()
            .name("yoink-drag".to_string())
            .spawn(move || {
                if let Err(error) = own.run(files, &events) {
                    tracing::warn!(%error, "files cannot be dragged here");
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "files cannot be dragged here");
        }
        carried
    }

    pub fn fetched(&self, files: &[PathBuf]) {
        if self.real.set(drop_list(files)).is_ok() {
            self.renew.store(true, Ordering::SeqCst);
            self.look_up();
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.look_up();
    }

    /// The drag only asks how to go on when something happens with the mouse.
    /// This tells it that something has.
    fn look_up(&self) {
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let thread = self.thread.load(Ordering::SeqCst);
        // SAFETY: a plain query about a thread that may be gone; `info` says
        // its size.
        let known = thread != 0 && unsafe { GetGUIThreadInfo(thread, &mut info) }.is_ok();
        if known && !info.hwndCapture.is_invalid() {
            pretend_to_move(info.hwndCapture);
        }
    }

    /// The whole life of the drag, on its thread.
    fn run(
        self: &Arc<Self>,
        files: ClipboardFiles,
        events: &async_channel::Sender<DragEvent>,
    ) -> Result<()> {
        let _ole = Ole::start()?;
        let away = match files {
            ClipboardFiles::Here(paths) | ClipboardFiles::Fetched(paths) => {
                let _ = self.real.set(drop_list(&paths));
                None
            }
            ClipboardFiles::Away(files) => Some(files),
        };
        let window = Window(unseen_window(CLASS, Some(wndproc))?);
        if self.cancelled.load(Ordering::SeqCst) {
            return Ok(());
        }
        // Another window that is always on top may come up and get it.
        if !(0..PRESS_TRIES).any(|_| gets_press(window.0)) {
            tracing::warn!("the press for the drag did not arrive");
            return Ok(());
        }
        let _ = events.try_send(DragEvent::Begun(self.number));
        // SAFETY: a static name; registering only looks its number up.
        let preferred = unsafe { RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) };
        let blocks = Arc::new(vec![(preferred, DROPEFFECT_COPY.0.to_le_bytes().to_vec())]);
        // SAFETY: our own window.
        unsafe {
            // From now on the mouse is this thread's, also until the drag has
            // begun.
            SetCapture(window.0);
            let _ = ShowWindow(window.0, SW_HIDE);
            self.thread.store(GetCurrentThreadId(), Ordering::SeqCst);
        }
        loop {
            self.renew.store(false, Ordering::SeqCst);
            let object = drag_object(away.clone(), Arc::clone(&blocks), Arc::clone(&self.real));
            let source: IDropSource = Source::new(self).into();
            let mut effect = DROPEFFECT::default();
            // SAFETY: objects of this thread, and OLE runs on it.
            let how = unsafe { DoDragDrop(&object, &source, DROPEFFECT_COPY, &mut effect) };
            let anew = how == DRAGDROP_S_CANCEL && self.renew.load(Ordering::SeqCst);
            if !anew || self.cancelled.load(Ordering::SeqCst) {
                let dropped = how == DRAGDROP_S_DROP && effect != DROPEFFECT::default();
                tracing::info!(dropped, how = how.0, "dragged files let go");
                break;
            }
            // Many programs decide once, when a drag comes in, whether they
            // take it. So it comes in again.
            // SAFETY: our own window.
            unsafe { SetCapture(window.0) };
            pretend_to_move(window.0);
        }
        self.stay_for_the_program(window.0);
        Ok(())
    }

    /// A program may read the files long after they were dropped. All its
    /// calls come to this thread.
    fn stay_for_the_program(&self, window: HWND) {
        let mut msg = MSG::default();
        // SAFETY: our own window; `msg` is live.
        unsafe {
            SetTimer(Some(window), 1, CHECK_MS, None);
            while Arc::strong_count(&self.real) > 1 && GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&msg);
            }
        }
    }

    /// Whether the cursor is over the window that the files were dragged out
    /// of. A copy there would only be a double.
    fn is_back_where_it_began(&self) -> bool {
        let mut at = POINT::default();
        // SAFETY: plain queries; `at` is live.
        self.origin.is_some_and(|thread| unsafe {
            GetCursorPos(&mut at).is_ok()
                && GetWindowThreadProcessId(WindowFromPoint(at), None) == thread
        })
    }
}

/// Whether the mouse gets to this window.
fn is_on_top(window: HWND) -> bool {
    let mut at = POINT::default();
    // SAFETY: plain queries; `at` is live.
    unsafe { GetCursorPos(&mut at).is_ok() && WindowFromPoint(at) == window }
}

/// Presses the button over the window, which lies above all others for that. `false`
/// when the press did not get there; then nothing is down any more.
fn gets_press(window: HWND) -> bool {
    let begun = Instant::now();
    while !(show_everywhere(window).is_ok() && is_on_top(window)) {
        if begun.elapsed() > PRESS {
            return false;
        }
        thread::sleep(LOOK);
    }
    // While it is down, the mouse belongs to the window it went down in, though that
    // has let go of it.
    if is_down(MouseButton::Left) {
        let _ = left_button(false);
    }
    if let Err(error) = left_button(true) {
        tracing::warn!(%error, "the button cannot be pressed for the drag");
        return false;
    }
    let there = pressed(window);
    if !there {
        let _ = left_button(false);
    }
    there
}

/// Tells a window that drags, or is about to, that the mouse has moved.
fn pretend_to_move(hwnd: HWND) {
    let held = WPARAM(MK_LBUTTON.0 as usize);
    // SAFETY: a message without pointers, to a window that may be gone.
    let _ = unsafe { PostMessageW(Some(hwnd), WM_MOUSEMOVE, held, LPARAM(0)) };
}

/// Waits for the button to be pressed over `window`; `false` when it is not
/// going to be. Where a press goes is only decided when it arrives, so the
/// window stays above all others until then.
fn pressed(window: HWND) -> bool {
    let (begun, mut msg) = (Instant::now(), MSG::default());
    while begun.elapsed() < PRESS {
        // SAFETY: `msg` is live, and the messages are those of this thread.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_LBUTTONDOWN && msg.hwnd == window {
                return true;
            }
            // SAFETY: as above.
            unsafe { DispatchMessageW(&msg) };
        }
        if !is_on_top(window) {
            let _ = show_everywhere(window);
        }
        let pause = LOOK.as_millis() as u32;
        // SAFETY: only waits.
        unsafe { MsgWaitForMultipleObjectsEx(None, pause, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
    }
    false
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        // The program in front stays there.
        return LRESULT(MA_NOACTIVATE as isize);
    }
    // SAFETY: the arguments of this call.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

/// Says when the drag is over.
#[implement(IDropSource)]
struct Source {
    drag: Arc<Carried>,
    /// Asked before, so there is a program that the files can go to.
    asked: Cell<bool>,
    /// When it came in, and what the program under the cursor has said last.
    entered: Instant,
    effect: Cell<DROPEFFECT>,
    /// When and where the button was released.
    released: Cell<Option<(Instant, POINT)>>,
    nudged: Cell<bool>,
}

impl Source {
    fn new(drag: &Arc<Carried>) -> Self {
        Self {
            drag: Arc::clone(drag),
            asked: Cell::new(false),
            entered: Instant::now(),
            effect: Cell::new(DROPEFFECT_NONE),
            released: Cell::new(None),
            nudged: Cell::new(false),
        }
    }

    /// The button is up over a program that does not take the files, but may only not
    /// know it yet: browsers have to ask the page first. Whether it is given a moment
    /// longer. The hand must not have gone on, or they would be dropped elsewhere.
    fn waits_for_answer(&self) -> bool {
        let mut now = POINT::default();
        // SAFETY: a live variable.
        let _ = unsafe { GetCursorPos(&mut now) };
        let (since, at) = self.released.get().unwrap_or((Instant::now(), now));
        self.released.set(Some((since, at)));
        let stays = (now.x - at.x).abs().max((now.y - at.y).abs()) <= STAYS_PX;
        let is_new = since.duration_since(self.entered) < NEW;
        let waits = self.effect.get() == DROPEFFECT_NONE && is_new && since.elapsed() < ANSWER;
        if waits && stays {
            thread::sleep(ANSWER_PAUSE);
            // The program is only asked again once the cursor has moved.
            let to_and_fro = if self.nudged.replace(!self.nudged.get()) {
                -1
            } else {
                1
            };
            let (x, y) = (now.x + to_and_fro, now.y);
            let _ = move_cursor(PxPoint { x, y });
        }
        waits && stays
    }
}

#[allow(non_snake_case, reason = "named by COM")]
impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        // What tells it to look up says that it is held.
        let held = keys.0 & MK_LBUTTON.0 != 0 && self.released.get().is_none();
        let set = |flag: &AtomicBool| flag.load(Ordering::SeqCst);
        if escape.as_bool() || set(&self.drag.cancelled) {
            DRAGDROP_S_CANCEL
        } else if !self.asked.replace(true) {
            S_OK
        } else if held {
            // Called off here, it begins anew at once.
            let anew = set(&self.drag.renew);
            if anew { DRAGDROP_S_CANCEL } else { S_OK }
        } else if self.drag.is_back_where_it_began() {
            DRAGDROP_S_CANCEL
        } else if self.waits_for_answer() {
            S_OK
        } else {
            DRAGDROP_S_DROP
        }
    }

    fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
        self.effect.set(effect);
        if effect != DROPEFFECT_NONE {
            return DRAGDROP_S_USEDEFAULTCURSORS;
        }
        // The same as OLE's own, but known to everybody: whoever drags in a window of this
        // PC from afar sees it too.
        // SAFETY: a cursor of Windows' own.
        unsafe { SetCursor(LoadCursorW(None, IDC_NO).ok()) };
        S_OK
    }
}

/// OLE on this thread.
struct Ole;

impl Ole {
    fn start() -> Result<Self> {
        // SAFETY: the thread is ours and pumps messages until it ends.
        unsafe { OleInitialize(None) }?;
        Ok(Self)
    }
}

impl Drop for Ole {
    fn drop(&mut self) {
        // SAFETY: pairs with the successful call in `start`.
        unsafe { OleUninitialize() };
    }
}

struct Window(HWND);

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: a window of this thread.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}
