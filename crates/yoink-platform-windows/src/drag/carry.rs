//! Lets a drag go on here: from a window nobody sees, with a press of the
//! button that belongs to Yoink.
//!
//! Windows drags on the thread that starts it, until the files are dropped and
//! often until the program there has all of them. So each drag has a thread
//! of its own, which stays for as long as a program has the files' data
//! object.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;

use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HWND, LPARAM, LRESULT, POINT,
    S_OK, WPARAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DoDragDrop, IDropSource, IDropSource_Impl, OleInitialize,
    OleUninitialize,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Input::KeyboardAndMouse::SetCapture;
use windows::Win32::UI::Shell::CFSTR_PREFERREDDROPEFFECT;
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetWindowThreadProcessId, KillTimer, MA_NOACTIVATE, MSG, PostMessageW, SW_HIDE, SetTimer,
    ShowWindow, WM_CLOSE, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_RBUTTONDOWN, WM_TIMER,
    WindowFromPoint,
};
use windows::core::{BOOL, HRESULT, PCWSTR, Result, implement, w};
use yoink_layout::PxPoint;
use yoink_platform::{ClipboardFiles, DragEvent};

use super::{show_around, unseen_window};
use crate::files::{drag_object, drop_list};

const CLASS: PCWSTR = w!("Yoink.DragCarry");
/// How far the window reaches around the cursor, in pixels.
const REACH: i32 = 32;
/// How long it waits for the press.
const PRESS_MS: u32 = 3_000;
/// How often it is checked whether a program still has the files.
const CHECK_MS: u32 = 500;

/// A drag that goes on here.
pub struct Carried {
    pub number: u64,
    cancelled: AtomicBool,
    /// The list of the files on this PC, once there is one. The data object
    /// holds it too.
    real: Arc<OnceLock<Vec<u8>>>,
    /// The window, as long as it waits for the press.
    hwnd: AtomicIsize,
    /// The thread whose window the files were dragged out of, if they are
    /// back on their own PC.
    origin: Option<u32>,
}

impl Carried {
    pub fn start(
        number: u64,
        files: ClipboardFiles,
        at: PxPoint,
        origin: Option<u32>,
        events: async_channel::Sender<DragEvent>,
    ) -> Arc<Self> {
        let carried = Arc::new(Self {
            number,
            cancelled: AtomicBool::new(false),
            real: Arc::default(),
            hwnd: AtomicIsize::new(0),
            origin,
        });
        let own = Arc::clone(&carried);
        let spawned = thread::Builder::new()
            .name("yoink-drag".to_string())
            .spawn(move || {
                if let Err(error) = own.run(files, at, &events) {
                    tracing::warn!(%error, "files cannot be dragged here");
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "files cannot be dragged here");
        }
        carried
    }

    pub fn fetched(&self, files: &[PathBuf]) {
        let _ = self.real.set(drop_list(files));
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let hwnd = self.hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            // SAFETY: posting to a window that may be gone fails harmlessly.
            let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
    }

    /// The whole life of the drag, on its thread.
    fn run(
        self: &Arc<Self>,
        files: ClipboardFiles,
        at: PxPoint,
        events: &async_channel::Sender<DragEvent>,
    ) -> Result<()> {
        let _ole = Ole::start()?;
        let away = match files {
            ClipboardFiles::Here(paths) | ClipboardFiles::Fetched(paths) => {
                self.fetched(&paths);
                None
            }
            ClipboardFiles::Away(files) => Some(files),
        };
        let window = Window(unseen_window(CLASS, Some(wndproc))?);
        show_around(window.0, at, REACH)?;
        self.hwnd.store(window.0.0 as isize, Ordering::SeqCst);
        // SAFETY: our own window.
        unsafe { SetTimer(Some(window.0), 1, PRESS_MS, None) };
        let _ = events.try_send(DragEvent::Ready(self.number));
        if self.cancelled.load(Ordering::SeqCst) || !pressed(window.0) {
            return Ok(());
        }
        self.hwnd.store(0, Ordering::SeqCst);
        // SAFETY: a static name; registering only looks its number up.
        let preferred = unsafe { RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) };
        let blocks = Arc::new(vec![(preferred, DROPEFFECT_COPY.0.to_le_bytes().to_vec())]);
        let object = drag_object(away, blocks, Arc::clone(&self.real));
        let source: IDropSource = Source(Arc::clone(self)).into();
        let mut effect = DROPEFFECT::default();
        // SAFETY: our own window, objects of this thread, and OLE runs on it.
        let how = unsafe {
            let _ = KillTimer(Some(window.0), 1);
            // A release that comes before the drag has begun is for this
            // thread too, and ends it.
            SetCapture(window.0);
            let _ = ShowWindow(window.0, SW_HIDE);
            DoDragDrop(&object, &source, DROPEFFECT_COPY, &mut effect)
        };
        let dropped = how == DRAGDROP_S_DROP && effect != DROPEFFECT::default();
        tracing::info!(dropped, how = how.0, "dragged files let go");
        drop(object);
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

/// Waits for the button to be pressed over `window`; `false` when it is not
/// going to be.
fn pressed(window: HWND) -> bool {
    let mut msg = MSG::default();
    // SAFETY: `msg` is live and filled in by `GetMessageW`.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        match msg.message {
            // The other one for those who have the buttons swapped.
            WM_LBUTTONDOWN | WM_RBUTTONDOWN if msg.hwnd == window => return true,
            WM_CLOSE | WM_TIMER if msg.hwnd == window => return false,
            _ => {}
        }
        // SAFETY: as above.
        unsafe { DispatchMessageW(&msg) };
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
struct Source(Arc<Carried>);

#[allow(non_snake_case, reason = "named by COM")]
impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() || self.0.cancelled.load(Ordering::SeqCst) {
            DRAGDROP_S_CANCEL
        } else if keys.0 & (MK_LBUTTON.0 | MK_RBUTTON.0) != 0 {
            S_OK
        } else if self.0.is_back_where_it_began() {
            DRAGDROP_S_CANCEL
        } else {
            DRAGDROP_S_DROP
        }
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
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
