//! What is to be seen of the cursor while it is lent (ADR 0024): nothing of the real
//! one, which works in a window that somebody uses from afar, and a picture of it where
//! this PC's own user has it.
//!
//! Windows hides the cursor in all programs for as long as this process wants that. When
//! it ends, however that happens, the cursor is there again and the picture gone (I10).
//! When the engine hangs, this thread sees to it (I1).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{
    ERROR_TIMEOUT, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{BITMAP, DeleteObject, GetObjectW, HBRUSH, HGDIOBJ};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Magnification::{MagInitialize, MagShowSystemCursor, MagUninitialize};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, CreateWindowExW, DI_NORMAL, DefWindowProcW, DestroyWindow,
    DispatchMessageW, DrawIconEx, GWLP_USERDATA, GetCursorInfo, GetCursorPos, GetIconInfo,
    GetMessageW, GetWindowLongPtrW, HICON, HTTRANSPARENT, HWND_TOPMOST, ICONINFO, KillTimer, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, SMTO_ABORTIFHUNG, SW_HIDE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageTimeoutW, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_APP, WM_NCHITTEST, WM_TIMER, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use yoink_layout::PxPoint;

use super::canvas::{self, Canvas};
use super::state::{self, STATE, WATCHDOG_MS};
use super::watchdog::swallow_permitted;

const CLASS: PCWSTR = w!("Yoink.CursorPicture");
/// Out of sight with the cursor, and the picture there if one is wanted.
const WM_LEND: u32 = WM_APP + 1;
/// The picture has another place.
const WM_MOVED: u32 = WM_APP + 2;
/// The cursor is to be seen again, now or once the shim is there.
const WM_BACK: u32 = WM_APP + 3;
const WM_STOP: u32 = WM_APP + 4;
/// Looks after both while the cursor is lent.
const LOOK: usize = 1;
const LOOK_MS: u32 = 250;
/// The shim needs so long at most until it is under the cursor.
const SHIM: usize = 2;
const SHIM_MS: u32 = 40;
/// How long the thread may take for something.
const TIMEOUT: Duration = Duration::from_secs(2);
const BACK_TIMEOUT_MS: u32 = 200;

/// No picture is wanted.
const NOWHERE: u64 = u64::MAX;

#[derive(Debug)]
struct Shared {
    /// Where the picture is to be, both coordinates in one.
    at: AtomicU64,
    /// The cursor is lent, and whether it is out of sight by now.
    lent: AtomicBool,
    hidden: AtomicBool,
}

fn pack(at: Option<PxPoint>) -> u64 {
    let both = |at: PxPoint| u64::from(at.x as u32) << 32 | u64::from(at.y as u32);
    at.map_or(NOWHERE, both)
}

fn unpack(at: u64) -> Option<PxPoint> {
    let (x, y) = ((at >> 32) as i32, at as i32);
    (at != NOWHERE).then_some(PxPoint { x, y })
}

/// The picture, if there is one.
static PICTURE: Mutex<Weak<Shared>> = Mutex::new(Weak::new());

/// Where this PC's own user has his cursor, though Windows may have it somewhere else, at
/// work for somebody from afar. `None` when he has it on another PC.
pub fn own_cursor() -> Option<POINT> {
    let picture = PICTURE.lock().unwrap_or_else(PoisonError::into_inner);
    let picture = picture.upgrade().filter(|shared| is_lent(shared));
    if let Some(shared) = picture {
        let at = unpack(shared.at.load(Ordering::SeqCst));
        return at.map(|PxPoint { x, y }| POINT { x, y });
    }
    let mut at = POINT::default();
    // SAFETY: a live variable.
    unsafe { GetCursorPos(&mut at) }.ok().map(|()| at)
}

/// The thread with the picture. Dropping it brings the cursor back.
#[derive(Debug)]
pub struct StandIn {
    /// As an integer: `HWND` is not `Send`.
    hwnd: isize,
    shared: Arc<Shared>,
    handle: Option<JoinHandle<()>>,
}

impl StandIn {
    /// `Err` carries `GetLastError`.
    pub fn spawn() -> Result<Self, u32> {
        let shared = Arc::new(Shared {
            at: AtomicU64::new(NOWHERE),
            lent: AtomicBool::new(false),
            hidden: AtomicBool::new(false),
        });
        *PICTURE.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&shared);
        let theirs = Arc::clone(&shared);
        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("yoink-cursor-picture".to_string())
            .spawn(move || run(&tx, &theirs))
            .map_err(|e| e.raw_os_error().map_or(ERROR_TIMEOUT.0, |c| c as u32))?;
        let hwnd = rx.recv_timeout(TIMEOUT).map_err(|_| ERROR_TIMEOUT.0)??;
        Ok(Self {
            hwnd,
            shared,
            handle: Some(handle),
        })
    }

    fn post(&self, message: u32) {
        let hwnd = Some(HWND(self.hwnd as _));
        // SAFETY: a message without pointers, to a window that may be gone.
        let _ = unsafe { PostMessageW(hwnd, message, WPARAM(0), LPARAM(0)) };
    }

    /// Hides the cursor, and leaves a picture of it at `at`. Returns whether it is out
    /// of sight already.
    pub fn lend(&self, at: Option<PxPoint>) -> bool {
        if !self.shared.lent.swap(true, Ordering::SeqCst) {
            self.shared.at.store(pack(at), Ordering::SeqCst);
            self.post(WM_LEND);
        }
        self.shared.hidden.load(Ordering::SeqCst)
    }

    pub fn move_to(&self, at: PxPoint) {
        self.shared.at.store(pack(Some(at)), Ordering::SeqCst);
        self.post(WM_MOVED);
    }

    /// The cursor is to be seen again wherever it is now, and the picture is gone. When it
    /// is `under_shim` that takes a moment, as nothing is to be seen then either.
    pub fn back(&self, under_shim: bool) {
        if !self.shared.lent.swap(false, Ordering::SeqCst) {
            return;
        }
        let (hwnd, wait) = (HWND(self.hwnd as _), WPARAM(under_shim.into()));
        // SAFETY: a message without pointers, to a window that may be gone. A thread that
        // hangs is not waited for.
        unsafe {
            let how = SMTO_ABORTIFHUNG;
            SendMessageTimeoutW(hwnd, WM_BACK, wait, LPARAM(0), how, BACK_TIMEOUT_MS, None);
        }
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        self.back(false);
        self.post(WM_STOP);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run(ready: &mpsc::Sender<Result<isize, u32>>, shared: &Arc<Shared>) {
    let hwnd = match create_window(shared) {
        Ok(hwnd) => hwnd,
        Err(code) => {
            let _ = ready.send(Err(code));
            return;
        }
    };
    // SAFETY: no preconditions. Without it the cursor cannot be hidden, and is seen at
    // work then.
    if !unsafe { MagInitialize() }.as_bool() {
        tracing::warn!("Windows does not let the cursor be hidden");
    }
    let _ = ready.send(Ok(hwnd.0 as isize));
    let mut msg = MSG::default();
    // SAFETY: a live variable; the messages of this thread, whose window goes at the end.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
        let _ = MagShowSystemCursor(true);
        let _ = MagUninitialize();
        let _ = DestroyWindow(hwnd);
    }
}

fn create_window(shared: &Arc<Shared>) -> Result<HWND, u32> {
    // SAFETY: `GetLastError` only reads thread-local state.
    let last_error = || unsafe { GetLastError() }.0;
    // SAFETY: a null module name returns this executable's handle.
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map_err(|_| last_error())?
        .into();
    let class = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        hbrBackground: HBRUSH::default(),
        lpszClassName: CLASS,
        ..Default::default()
    };
    // The mouse goes through it, and it never takes the focus.
    let style =
        WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    // SAFETY: a complete class, which another thread may have registered before, and a
    // window of this thread. What it points to lives as long as the thread.
    unsafe {
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            style,
            CLASS,
            w!("yoink-cursor-picture"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(hinst),
            None,
        );
        let hwnd = hwnd.map_err(|_| last_error())?;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::as_ptr(shared) as isize);
        Ok(hwnd)
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: set right after the window was made, and alive as long as its thread.
    let shared = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared).as_ref() };
    let Some(shared) = shared else {
        // SAFETY: the default for a window that is being made.
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    };
    let work = || match msg {
        WM_LEND => lend(hwnd, shared),
        WM_MOVED => place(hwnd, shared),
        // Later, if the shim is not there yet.
        // SAFETY: a window of this thread.
        WM_BACK if w.0 != 0 => unsafe {
            SetTimer(Some(hwnd), SHIM, SHIM_MS, None);
        },
        WM_BACK => back(hwnd, shared),
        WM_TIMER if w.0 == SHIM => back(hwnd, shared),
        WM_TIMER if w.0 == LOOK => look(hwnd, shared),
        // SAFETY: ends the loop of this thread.
        WM_STOP => unsafe { PostQuitMessage(0) },
        _ => {}
    };
    // No panic may reach Windows (I5).
    let _ = catch_unwind(AssertUnwindSafe(work));
    match msg {
        WM_LEND | WM_MOVED | WM_BACK | WM_TIMER | WM_STOP => LRESULT(0),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        // SAFETY: the default for all else.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

fn is_lent(shared: &Shared) -> bool {
    shared.lent.load(Ordering::SeqCst)
}

/// The picture comes first, so that there is a cursor all the time.
fn lend(hwnd: HWND, shared: &Shared) {
    // SAFETY: a window of this thread.
    let _ = unsafe { KillTimer(Some(hwnd), SHIM) };
    if !is_lent(shared) {
        return;
    }
    let at = unpack(shared.at.load(Ordering::SeqCst));
    if let Some((picture, tip)) = at.and_then(picture_of_cursor) {
        TIP.set((tip.x, tip.y));
        let PxPoint { x, y } = at.unwrap_or_default();
        picture.show(hwnd, x - tip.x, y - tip.y);
        let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
        // SAFETY: a window of this thread, and a wait for the screen.
        unsafe {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
            let _ = DwmFlush();
        }
    }
    // It may have been taken back meanwhile.
    if is_lent(shared) {
        // SAFETY: no preconditions, and a window of this thread.
        unsafe {
            let _ = MagShowSystemCursor(false);
            SetTimer(Some(hwnd), LOOK, LOOK_MS, None);
        }
        shared.hidden.store(true, Ordering::SeqCst);
    }
}

fn back(hwnd: HWND, shared: &Shared) {
    if is_lent(shared) {
        // Lent again meanwhile.
        return;
    }
    shared.hidden.store(false, Ordering::SeqCst);
    // SAFETY: no preconditions, and a window of this thread.
    unsafe {
        let _ = MagShowSystemCursor(true);
        let _ = ShowWindow(hwnd, SW_HIDE);
        let _ = KillTimer(Some(hwnd), LOOK);
        let _ = KillTimer(Some(hwnd), SHIM);
    }
}

fn place(hwnd: HWND, shared: &Shared) {
    if let Some(PxPoint { x, y }) = unpack(shared.at.load(Ordering::SeqCst)) {
        let (tip_x, tip_y) = TIP.get();
        let flags = SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER;
        // SAFETY: a window of this thread.
        let _ = unsafe { SetWindowPos(hwnd, None, x - tip_x, y - tip_y, 0, 0, flags) };
    }
}

fn look(hwnd: HWND, shared: &Shared) {
    if !swallow_permitted(STATE.heartbeat_ms(), state::now_ms(), WATCHDOG_MS) {
        // The hooks do not keep anything any more, so his hand moves the real one.
        shared.lent.store(false, Ordering::SeqCst);
        return back(hwnd, shared);
    }
    // Another window that is always on top may have come since then.
    let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
    // SAFETY: a window of this thread.
    let _ = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) };
}

thread_local! {
    /// Where the tip of the cursor is in the picture.
    static TIP: std::cell::Cell<(i32, i32)> = const { std::cell::Cell::new((0, 0)) };
}

/// How the cursor looks now, and where its tip is in that. `None` while there is none:
/// some programs hide it while somebody writes.
fn picture_of_cursor(at: PxPoint) -> Option<(Canvas, POINT)> {
    let mut about = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a live variable that says its size.
    unsafe { GetCursorInfo(&mut about) }.ok()?;
    if about.flags != CURSOR_SHOWING || about.hCursor.is_invalid() {
        return None;
    }
    let icon = HICON(about.hCursor.0);
    let (mut info, mut size) = (ICONINFO::default(), BITMAP::default());
    // SAFETY: live variables that know their size. The two bitmaps are ours, and freed.
    unsafe {
        GetIconInfo(icon, &mut info).ok()?;
        let has_colour = !info.hbmColor.is_invalid();
        let bitmap = if has_colour {
            info.hbmColor
        } else {
            info.hbmMask
        };
        let bytes = size_of::<BITMAP>() as i32;
        GetObjectW(HGDIOBJ(bitmap.0), bytes, Some((&raw mut size).cast()));
        let _ = DeleteObject(info.hbmMask.into());
        if has_colour {
            let _ = DeleteObject(info.hbmColor.into());
        } else {
            // Two masks, one below the other.
            size.bmHeight /= 2;
        }
    }
    let tip = POINT {
        x: info.xHotspot as i32,
        y: info.yHotspot as i32,
    };
    let corner = POINT {
        x: at.x - tip.x,
        y: at.y - tip.y,
    };
    let picture = canvas::draw(size.bmWidth, size.bmHeight, corner, |dc| {
        // SAFETY: a cursor of some program, which is drawn into our own picture.
        let _ = unsafe { DrawIconEx(dc, 0, 0, icon, 0, 0, 0, None, DI_NORMAL) };
    })?;
    Some((picture, tip))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::time::Instant;

    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;

    use super::*;
    use crate::input::WinCursorPresenter;
    use yoink_platform::CursorPresenter as _;

    /// The area around a place on the screen, as programs draw it: the cursor itself is
    /// not in there, but its picture is.
    fn around(PxPoint { x, y }: PxPoint) -> Vec<u32> {
        canvas::of_screen(POINT { x, y }, 16, 24).unwrap()
    }

    fn cursor() -> (i32, i32) {
        let mut at = POINT::default();
        // SAFETY: a live variable.
        unsafe { GetCursorPos(&mut at) }.unwrap();
        (at.x, at.y)
    }

    #[track_caller]
    fn soon(what: &str, limit: u64, mut is: impl FnMut() -> bool) {
        let start = Instant::now();
        while !is() {
            assert!(start.elapsed() < Duration::from_millis(limit), "{what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    const MINE: PxPoint = PxPoint { x: 700, y: 500 };

    /// The tests after this one do not expect the cursor in their windows.
    struct Away;

    impl Drop for Away {
        fn drop(&mut self) {
            // SAFETY: a plain call.
            let _ = unsafe { SetCursorPos(2, 2) };
        }
    }

    fn begin() -> (WinCursorPresenter, Vec<u32>) {
        // SAFETY: a plain setting.
        let _ =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        STATE.beat(state::now_ms());
        let mut presenter = WinCursorPresenter::new();
        presenter.show_at(MINE).unwrap();
        thread::sleep(Duration::from_millis(100));
        let before = around(MINE);
        (presenter, before)
    }

    /// The cursor goes to work somewhere else, and what is seen of it is a picture at its
    /// place, which follows the own hand. Then it is there again.
    #[test]
    #[ignore = "moves the cursor"]
    fn a_picture_stays_while_the_cursor_works() {
        let _away = Away;
        let (mut presenter, before) = begin();
        let start = Instant::now();
        soon("hidden", 500, || presenter.lend(Some(MINE)).unwrap());
        println!("out of sight after {:?}", start.elapsed());
        assert_ne!(around(MINE), before, "a picture of it");
        // SAFETY: a plain call.
        unsafe { SetCursorPos(1_200, 300) }.unwrap();
        let there = PxPoint { x: 760, y: 540 };
        let empty = around(there);
        presenter.move_picture(there);
        soon("follows", 300, || {
            around(there) != empty && around(MINE) == before
        });
        assert_eq!(cursor(), (1_200, 300));
        let start = Instant::now();
        presenter.take_back(Some(there)).unwrap();
        println!("back after {:?}", start.elapsed());
        assert_eq!(cursor(), (there.x, there.y));
        soon("no picture", 300, || around(there) == empty);
        // As often as somebody clicks while the own hand moves.
        for _ in 0..20 {
            soon("hidden", 500, || presenter.lend(Some(there)).unwrap());
            presenter.take_back(Some(there)).unwrap();
        }
        soon("no picture", 300, || around(there) == empty);
    }

    /// The hooks let everything through when the engine hangs. The hand that moves the
    /// cursor then has to see it.
    #[test]
    #[ignore = "moves the cursor"]
    fn a_hanging_engine_gives_the_cursor_back() {
        let _away = Away;
        let (mut presenter, before) = begin();
        STATE.lend();
        soon("hidden", 500, || presenter.lend(Some(MINE)).unwrap());
        assert_ne!(around(MINE), before);
        assert!(STATE.keeps(true, state::now_ms()));
        let start = Instant::now();
        soon("back", 3_000, || around(MINE) == before);
        assert!(start.elapsed() > Duration::from_millis(1_500), "not before");
        assert!(!STATE.keeps(true, state::now_ms()) && !STATE.is_lent());
        STATE.beat(state::now_ms());
        presenter.take_back(Some(MINE)).unwrap();
        STATE.reset();
    }
}
