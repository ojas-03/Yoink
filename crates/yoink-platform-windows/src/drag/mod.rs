//! [`FileDrags`] for Windows (phase-5b plan T2, ADR 0020).
//!
//! Each half is a window that nobody sees, all over the desktop for a moment
//! only: one catches the release that ends a drag on this PC, the other the
//! press that lets one go on here.

mod carry;
mod catch;
mod drops;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use windows::Win32::Foundation::{ERROR_CLASS_ALREADY_EXISTS, GetLastError, HANDLE, HWND};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, FindWindowExW, GUITHREADINFO, GetClassNameW, GetGUIThreadInfo, GetPropW,
    GetSystemMetrics, GetWindowThreadProcessId, HWND_MESSAGE, HWND_TOPMOST, RegisterClassW,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SetPropW, SetWindowPos, WNDCLASSW, WNDPROC, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{Error, PCWSTR, Result, w};
use yoink_layout::PxPoint;
use yoink_platform::{ClipboardFiles, DragEvent, FileDrags, InputError};

use carry::Carried;
use catch::Catcher;
pub use drops::{FileDrop, take_drops};

/// Where the files that were taken last come from.
struct Origin {
    /// The thread whose window they were dragged out of. Every folder window
    /// has one of its own.
    thread: u32,
    files: Vec<PathBuf>,
}

/// The Win32 [`FileDrags`].
pub struct WinFileDrags {
    catcher: Catcher,
    origin: Arc<Mutex<Option<Origin>>>,
    /// The last drag that went on here.
    carried: Mutex<Option<Arc<Carried>>>,
    tx: async_channel::Sender<DragEvent>,
    rx: async_channel::Receiver<DragEvent>,
}

impl WinFileDrags {
    /// Fails when Windows gives it no window; then nothing can be dragged to
    /// another PC, and all else works.
    pub fn new() -> std::result::Result<Self, InputError> {
        let (tx, rx) = async_channel::unbounded();
        let origin = Arc::default();
        let catcher = Catcher::new(tx.clone(), Arc::clone(&origin)).map_err(InputError::Os)?;
        Ok(Self {
            catcher,
            origin,
            carried: Mutex::default(),
            tx,
            rx,
        })
    }
}

impl std::fmt::Debug for WinFileDrags {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WinFileDrags").finish_non_exhaustive()
    }
}

impl FileDrags for WinFileDrags {
    fn dragging(&self) -> bool {
        dragging_thread().is_some()
    }

    fn take(&self, at: PxPoint) -> bool {
        dragging_thread().is_some_and(|thread| self.catcher.take(at, thread))
    }

    fn carry(&self, number: u64, files: ClipboardFiles) {
        let origin = lock(&self.origin);
        let origin = origin.as_ref().filter(
            |origin| matches!(&files, ClipboardFiles::Here(paths) if *paths == origin.files),
        );
        let origin = origin.map(|origin| origin.thread);
        let carried = Carried::start(number, files, origin, self.tx.clone());
        if let Some(last) = lock(&self.carried).replace(carried) {
            last.cancel();
        }
    }

    fn fetched(&self, number: u64, files: Vec<PathBuf>) {
        if let Some(carried) = lock(&self.carried).as_ref()
            && carried.number == number
        {
            carried.fetched(&files);
        }
    }

    fn cancel(&self) {
        if let Some(carried) = lock(&self.carried).as_ref() {
            carried.cancel();
        }
    }

    fn events(&self) -> async_channel::Receiver<DragEvent> {
        self.rx.clone()
    }
}

impl Drop for WinFileDrags {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The thread that is dragging something, if one is. All programs do it with
/// OLE, which has the mouse captured by a hidden window meanwhile. Every
/// thread has its own.
fn dragging_thread() -> Option<u32> {
    for parent in [None, Some(HWND_MESSAGE)] {
        let mut last = None;
        // SAFETY: plain queries; a window that is gone ends the search.
        while let Ok(hwnd) =
            unsafe { FindWindowExW(parent, last, w!("CLIPBRDWNDCLASS"), PCWSTR::null()) }
        {
            // SAFETY: as above.
            let thread = unsafe { GetWindowThreadProcessId(hwnd, None) };
            if has_capture(thread, hwnd) {
                return Some(thread);
            }
            last = Some(hwnd);
        }
    }
    None
}

fn has_capture(thread: u32, hwnd: HWND) -> bool {
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a plain query; `info` is live and says its size.
    let known = unsafe { GetGUIThreadInfo(thread, &mut info) }.is_ok();
    known && info.hwndCapture == hwnd
}

/// Whether this window, which has captured the mouse, is one that drags.
fn drags(hwnd: HWND) -> bool {
    let mut class = [0; 32];
    // SAFETY: a plain query into a live local.
    let length = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
    let name = PCWSTR(class.as_ptr());
    // SAFETY: both end with a zero, `class` because there is more room than was used.
    length > 0 && unsafe { name.as_wide() == w!("CLIPBRDWNDCLASS").as_wide() }
}

/// A hidden window of the calling thread that nobody ever sees, topmost, and
/// that never takes the focus.
fn unseen_window(class: PCWSTR, wndproc: WNDPROC) -> Result<HWND> {
    // SAFETY: the class is complete and its name static; the window belongs to
    // this thread.
    unsafe {
        let module = GetModuleHandleW(PCWSTR::null())?;
        let about = WNDCLASSW {
            lpfnWndProc: wndproc,
            hInstance: module.into(),
            lpszClassName: class,
            ..Default::default()
        };
        if RegisterClassW(&about) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(Error::from_thread());
        }
        // With nothing to draw on, however large, it costs nothing to show.
        let style = WS_EX_NOREDIRECTIONBITMAP | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        let module = Some(module.into());
        let title = PCWSTR::null();
        let hwnd = CreateWindowExW(
            style, class, title, WS_POPUP, 0, 0, 0, 0, None, None, module, None,
        )?;
        // It covers the whole screen for a moment. The taskbar need not make
        // way for it.
        SetPropW(hwnd, w!("NonRudeHWND"), Some(HANDLE(1 as _)))?;
        SetPropW(hwnd, MINE, Some(HANDLE(1 as _)))?;
        Ok(hwnd)
    }
}

/// On the windows that nobody ever sees.
const MINE: PCWSTR = w!("Yoink.Drag");

/// Whether it is one of those. They lie above all others for a moment, and have to.
pub fn is_drag_window(hwnd: HWND) -> bool {
    // SAFETY: a plain query, also about a window that is gone.
    !unsafe { GetPropW(hwnd, MINE) }.is_invalid()
}

/// Shows such a window all over the desktop. The hand goes on moving, so
/// there is no telling where the cursor is by the time the button counts.
fn show_everywhere(hwnd: HWND) -> Result<()> {
    // SAFETY: plain getters.
    let metric = |index| unsafe { GetSystemMetrics(index) };
    let (x, y) = (metric(SM_XVIRTUALSCREEN), metric(SM_YVIRTUALSCREEN));
    let (w, h) = (metric(SM_CXVIRTUALSCREEN), metric(SM_CYVIRTUALSCREEN));
    show(hwnd, x, y, w, h)
}

fn show(hwnd: HWND, x: i32, y: i32, w: i32, h: i32) -> Result<()> {
    let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
    // SAFETY: a window of the calling thread.
    unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, flags) }
}
