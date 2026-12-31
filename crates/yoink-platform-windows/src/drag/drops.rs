//! Files that the user drops on Yoink's own window.
//!
//! Windows does not tell an administrator's window about the drags of other programs, but
//! it does hand it files that are dropped there the old way (`WM_DROPFILES`, ADR 0020).
//! That says nothing before the button is released. So while something is being dragged,
//! and only then, this looks where the cursor is.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;

use async_channel::Sender;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Ole::RevokeDragDrop;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{
    DefSubclassProc, DragAcceptFiles, DragFinish, DragQueryPoint, HDROP, RemoveWindowSubclass,
    SetWindowSubclass,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, EVENT_SYSTEM_CAPTURESTART, GA_ROOT, GetAncestor, GetCursorPos,
    KillTimer, MSGFLT_ALLOW, SetTimer, WINEVENT_OUTOFCONTEXT, WM_COPYDATA, WM_DROPFILES,
    WM_NCDESTROY, WM_TIMER, WindowFromPoint,
};

use super::catch::WM_COPYGLOBALDATA;
use super::{dragging_thread, drags};
use crate::files::dropped_paths;
use crate::window::{WindowError, find_own_windows, os_error};

/// Names our part of the window among those of others, and its timer.
const ID: usize = 0x594F_494E;
/// How often it looks where the cursor is, during a drag.
const CHECK_MS: u32 = 60;

/// What somebody does with files over Yoink's window. Places are in its contents, at
/// 96 dpi.
#[derive(Debug, Clone, PartialEq)]
pub enum FileDrop {
    /// Something is dragged over this place. Nobody says whether that is files.
    Over((f32, f32)),
    /// Not any more.
    Gone,
    /// These were dropped there.
    Dropped(Vec<PathBuf>, (f32, f32)),
}

thread_local! {
    /// The windows of this thread that take files.
    static TAKING: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
}

/// What belongs to one of them.
struct Drops {
    events: Sender<FileDrop>,
    /// The last place something was dragged over.
    over: Option<(f32, f32)>,
}

/// Lets files be dropped on every top-level window of this thread titled exactly
/// `title`, and says so on `events` until the window is gone.
///
/// Returns `Ok(true)` if at least one window was found, `Ok(false)` if none.
pub fn take_drops(title: &str, events: &Sender<FileDrop>) -> Result<bool, WindowError> {
    let windows = find_own_windows(title)?;
    for &hwnd in &windows {
        let drops = Drops {
            events: events.clone(),
            over: None,
        };
        // SAFETY: a window of this thread. It
        // owns `drops` from here on, until it is destroyed. Programs with fewer rights may
        // send it these messages, which say no more than what the user drops.
        unsafe {
            // GPUI has promised to take drops the new way, which never come.
            let _ = RevokeDragDrop(hwnd);
            for message in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
                // Without administrator rights this may be refused, and is not needed.
                let _ = ChangeWindowMessageFilterEx(hwnd, message, MSGFLT_ALLOW, None);
            }
            let drops = Box::into_raw(Box::new(drops));
            if !SetWindowSubclass(hwnd, Some(on_message), ID, drops as usize).as_bool() {
                drop(Box::from_raw(drops));
                let error = windows::core::Error::from_thread();
                return Err(os_error("SetWindowSubclass", &error));
            }
            DragAcceptFiles(hwnd, true);
        }
        let first = TAKING.with(|all| {
            let mut all = all.borrow_mut();
            all.push(hwnd.0 as isize);
            all.len() == 1
        });
        if first {
            let start = EVENT_SYSTEM_CAPTURESTART;
            // SAFETY: a static function. It is called in this thread's own message loop.
            let hook = unsafe {
                SetWinEventHook(
                    start,
                    start,
                    None,
                    Some(on_capture),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            if hook.is_invalid() {
                // Files can still be dropped. Only the light is missing.
                tracing::warn!("drags over Yoink's window go unseen");
            }
        }
    }
    Ok(!windows.is_empty())
}

/// A window somewhere has captured the mouse. When that is a drag, our windows look where
/// the cursor is.
unsafe extern "system" fn on_capture(
    _: HWINEVENTHOOK,
    _: u32,
    hwnd: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    let _ = catch_unwind(|| {
        if !drags(hwnd) {
            return;
        }
        TAKING.with(|all| {
            for &window in all.borrow().iter() {
                // SAFETY: a window of this thread. One that is gone only gives an error.
                unsafe { SetTimer(Some(HWND(window as _)), ID, CHECK_MS, None) };
            }
        });
    });
}

unsafe extern "system" fn on_message(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    drops: usize,
) -> LRESULT {
    let ours = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: made in `take_drops`, freed below with the window's last message, and
        // used by nobody else.
        let state = unsafe { &mut *(drops as *mut Drops) };
        match msg {
            WM_DROPFILES => {
                state.on_drop(hwnd, HDROP(w.0 as _));
                true
            }
            WM_TIMER if w.0 == ID => {
                state.look(hwnd);
                true
            }
            _ => false,
        }
    }));
    if ours.unwrap_or(true) && msg != WM_NCDESTROY {
        return LRESULT(0);
    }
    // SAFETY: the arguments of this call. After the last message nobody uses `drops`.
    unsafe {
        if msg == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(on_message), ID);
            TAKING.with(|all| all.borrow_mut().retain(|window| *window != hwnd.0 as isize));
            drop(Box::from_raw(drops as *mut Drops));
        }
        DefSubclassProc(hwnd, msg, w, l)
    }
}

impl Drops {
    fn on_drop(&mut self, hwnd: HWND, list: HDROP) {
        let mut at = POINT::default();
        // SAFETY: Windows gives this window the list, to free after use.
        let files = unsafe {
            let _ = DragQueryPoint(list, &mut at);
            let files = dropped_paths(list);
            DragFinish(list);
            files
        };
        self.over = None;
        // Any program can send that message. The user's cursor is here when he drops
        // something.
        if cursor_in(hwnd).is_none() || files.is_empty() {
            let _ = self.events.try_send(FileDrop::Gone);
            return;
        }
        let at = at_96_dpi(hwnd, at);
        let _ = self.events.try_send(FileDrop::Dropped(files, at));
    }

    /// Where something is dragged now. It stops looking when nothing is.
    fn look(&mut self, hwnd: HWND) {
        let dragging = dragging_thread().is_some();
        if !dragging {
            // SAFETY: our own timer.
            let _ = unsafe { KillTimer(Some(hwnd), ID) };
        }
        let over = cursor_in(hwnd).filter(|_| dragging);
        if over != self.over {
            self.over = over;
            let said = over.map_or(FileDrop::Gone, FileDrop::Over);
            let _ = self.events.try_send(said);
        }
    }
}

/// Where the cursor is in this window, if it is there and nothing covers that place.
fn cursor_in(hwnd: HWND) -> Option<(f32, f32)> {
    let mut at = POINT::default();
    // SAFETY: plain queries with a live local.
    unsafe {
        GetCursorPos(&mut at).ok()?;
        if GetAncestor(WindowFromPoint(at), GA_ROOT) != hwnd {
            return None;
        }
        ScreenToClient(hwnd, &mut at).ok().ok()?;
    }
    Some(at_96_dpi(hwnd, at))
}

fn at_96_dpi(hwnd: HWND, at: POINT) -> (f32, f32) {
    // SAFETY: a plain query.
    let scale = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0;
    (at.x as f32 / scale, at.y as f32 / scale)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::UI::WindowsAndMessaging::SendMessageW;

    use super::*;
    use crate::files::drop_list;
    use crate::window::tests::{TestWindow, unique_title};

    /// The list of files as Windows hands it to a window.
    fn list(paths: &[PathBuf]) -> HDROP {
        let bytes = drop_list(paths);
        // SAFETY: as much as is copied.
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).unwrap();
            let to = GlobalLock(memory).cast::<u8>();
            to.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
            let _ = GlobalUnlock(memory);
            HDROP(memory.0)
        }
    }

    /// Another program can send the message, but the user's cursor is elsewhere then: the
    /// test window lies outside of every screen. What the window did before it still does,
    /// and nothing of ours is left when it is gone.
    #[test]
    fn a_drop_without_the_users_cursor_is_none() {
        let title = unique_title("Drops");
        let window = TestWindow::create(&title);
        let (events, got) = async_channel::unbounded();
        assert!(take_drops(&title, &events).unwrap());
        assert!(!take_drops(&unique_title("None"), &events).unwrap());
        let files = list(&[PathBuf::from(r"C:\secret.txt")]);
        // SAFETY: our own window, which frees the list.
        unsafe { SendMessageW(window.0, WM_DROPFILES, Some(WPARAM(files.0 as usize)), None) };
        assert_eq!(got.try_recv().unwrap(), FileDrop::Gone);
        assert!(got.is_empty());
        assert!(crate::window::hide_own_window(&title).unwrap());
        assert_eq!(events.sender_count(), 2);
        drop(window);
        assert_eq!(events.sender_count(), 1);
        assert!(TAKING.with(|all| all.borrow().is_empty()));
    }
}
