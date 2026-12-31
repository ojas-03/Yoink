//! With real windows, so they only run when asked to. Windows' own capture
//! needs the normal desktop; the other way works on every one.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod away;
mod icon;
mod pile;
mod pull;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, GetDC, GetPixel,
    InvalidateRect, PAINTSTRUCT, ReleaseDC, UpdateWindow,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_CONTEXT_UNAWARE,
    SetProcessDpiAwarenessContext, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, FindWindowExW, FindWindowW, GWL_EXSTYLE, GWLP_HWNDPARENT, GWLP_USERDATA,
    GetClientRect, GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
    GetWindowRect, IsWindow, IsWindowVisible, MF_STRING, MSG, PostMessageW, PostQuitMessage,
    RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE,
    SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SendMessageW,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_TOPALIGN,
    TrackPopupMenu, WINDOW_EX_STYLE, WM_APP, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CLOSE,
    WM_DESTROY, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEHWHEEL,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SIZING, WM_SYSKEYDOWN, WM_XBUTTONDOWN, WM_XBUTTONUP,
    WMSZ_BOTTOMRIGHT, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    WS_VISIBLE,
};
use windows::core::{HSTRING, w};
use yoink_layout::PxPoint;
use yoink_media::{FilmPart, Picture, Tile};
use yoink_platform::{
    FilmLook, Hitch, InputEvent, Look, MouseButton, PATIENCE, ShownEvent, ShownId, ShownInput,
    ShownState, ShownWindow, WindowCatalog as _, WindowGone, WindowId, WindowStage as _,
    WindowView,
};

use super::asked::Asked;
use super::captured::Captured;
use super::card::Card;
use super::catalog::WinWindowCatalog;
use super::family::family;
use super::film::Maker;
use super::pane::PANE;
use super::sight::is_covered;
use super::stage::{Shown, WinWindowStage};
use super::{frame, view};

/// Opens a menu at this place of the screen.
const OPEN_MENU: u32 = WM_APP + 1;
/// Opens a white dialog at this place and of this size, both in one number.
const OPEN_DIALOG: u32 = WM_APP + 2;

/// A window of one colour, on a thread of its own. It never takes the focus.
/// How often the wheel was turned over one of them, and the left button released.
static WHEELS: AtomicU32 = AtomicU32::new(0);
static RELEASES: AtomicU32 = AtomicU32::new(0);
/// The program does nothing else for so many milliseconds.
const BUSY: u32 = WM_APP + 9;

struct Painted {
    hwnd: isize,
    color: Arc<AtomicU32>,
}

unsafe extern "system" fn paint(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: plain drawing on a window of this thread; its color lives as
    // long as the test.
    unsafe {
        match msg {
            WM_PAINT => {
                let color = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const AtomicU32);
                let (mut ps, mut all) = (PAINTSTRUCT::default(), RECT::default());
                let dc = BeginPaint(hwnd, &mut ps);
                let _ = GetClientRect(hwnd, &mut all);
                let brush = CreateSolidBrush(COLORREF(color.load(Ordering::SeqCst)));
                FillRect(dc, &all, brush);
                let _ = DeleteObject(brush.into());
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                WHEELS.fetch_add(1, Ordering::SeqCst);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                RELEASES.fetch_add(1, Ordering::SeqCst);
                LRESULT(0)
            }
            BUSY => {
                std::thread::sleep(Duration::from_millis(w.0 as u64));
                LRESULT(0)
            }
            WM_APP => {
                let _ = InvalidateRect(Some(hwnd), None, false);
                let _ = UpdateWindow(hwnd);
                LRESULT(0)
            }
            OPEN_MENU => {
                // Takes the messages of this thread until the menu closes.
                let menu = CreatePopupMenu().unwrap();
                AppendMenuW(menu, MF_STRING, 1, w!("An entry of a menu")).unwrap();
                let (x, y) = (w.0 as i32, l.0 as i32);
                let how = TPM_LEFTALIGN | TPM_TOPALIGN | TPM_NONOTIFY;
                let _ = TrackPopupMenu(menu, how, x, y, None, hwnd, None);
                let _ = DestroyMenu(menu);
                LRESULT(0)
            }
            OPEN_DIALOG => {
                let two = |n: usize| ((n & 0xFFFF) as i32, (n >> 16) as i32);
                let ((x, y), (wide, high)) = (two(w.0), two(l.0 as usize));
                let (kind, look) = (w!("EDIT"), WS_POPUP | WS_VISIBLE);
                let quiet = WS_EX_NOACTIVATE;
                let owner = Some(hwnd);
                let dialog = CreateWindowExW(
                    quiet, kind, None, look, x, y, wide, high, owner, None, None, None,
                );
                LRESULT(dialog.unwrap().0 as isize)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

impl Painted {
    fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self::open((x, y), (width, height), false)
    }

    /// An `old` one knows nothing of scaling: Windows makes it larger.
    fn open(at: (i32, i32), size: (i32, i32), old: bool) -> Self {
        Self::make(at, size, old, WINDOW_EX_STYLE(0))
    }

    /// With this style, besides that of all of them.
    fn make(
        (x, y): (i32, i32),
        (width, height): (i32, i32),
        old: bool,
        more: WINDOW_EX_STYLE,
    ) -> Self {
        let color = Arc::new(AtomicU32::new(0));
        let (theirs, (tx, rx)) = (Arc::clone(&color), mpsc::channel());
        std::thread::spawn(move || {
            // SAFETY: a window of this thread, which pumps its messages.
            unsafe {
                if old {
                    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE);
                }
                let class = WNDCLASSW {
                    lpfnWndProc: Some(paint),
                    lpszClassName: w!("Yoink.Painted"),
                    ..Default::default()
                };
                RegisterClassW(&class);
                let style = WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | more;
                let (name, title) = (class.lpszClassName, w!("Painted"));
                let hwnd = CreateWindowExW(
                    style, name, title, WS_POPUP, x, y, width, height, None, None, None, None,
                )
                .unwrap();
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::as_ptr(&theirs) as isize);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                tx.send(hwnd.0 as isize).unwrap();
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&msg);
                }
            }
        });
        let hwnd = rx.recv().unwrap();
        Self { hwnd, color }
    }

    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as _)
    }

    /// Has this shade of gray when it returns.
    fn show(&self, shade: u8) {
        let color = u32::from_le_bytes([shade, shade, shade, 0]);
        self.color.store(color, Ordering::SeqCst);
        // SAFETY: a message of ours without pointers.
        unsafe { SendMessageW(self.hwnd(), WM_APP, None, None) };
    }

    fn close(&self) {
        // SAFETY: as above.
        unsafe { SendMessageW(self.hwnd(), WM_CLOSE, None, None) };
    }

    /// Opens a menu there, and says which window that is.
    fn open_menu(&self, x: i32, y: i32) -> HWND {
        let (w, l) = (WPARAM(x as usize), LPARAM(y as isize));
        // SAFETY: a message of ours without pointers.
        unsafe { PostMessageW(Some(self.hwnd()), OPEN_MENU, w, l) }.unwrap();
        let start = Instant::now();
        loop {
            // The last one may still be on its way out.
            let menus = family(self.hwnd());
            std::thread::sleep(Duration::from_millis(5));
            match menus[..] {
                [menu] if menus == family(self.hwnd()) => return menu,
                _ => assert!(start.elapsed() < Duration::from_secs(2), "no menu"),
            }
        }
    }

    /// Opens a white dialog of it, made by the same thread. It goes with it.
    fn open_dialog(&self, x: i32, y: i32, width: i32, height: i32) -> HWND {
        let (w, l) = (
            WPARAM((x | y << 16) as usize),
            LPARAM((width | height << 16) as isize),
        );
        // SAFETY: a message of ours without pointers.
        HWND(unsafe { SendMessageW(self.hwnd(), OPEN_DIALOG, Some(w), Some(l)) }.0 as _)
    }

    fn close_menu(&self) {
        // SAFETY: as above.
        unsafe { PostMessageW(Some(self.hwnd()), WM_CANCELMODE, WPARAM(0), LPARAM(0)) }.unwrap();
    }

    /// From now on it is a dialog of `owner`, which waits for it.
    fn ask_for(self, owner: &Self) -> Self {
        // SAFETY: our own windows.
        unsafe {
            SetWindowLongPtrW(self.hwnd(), GWLP_HWNDPARENT, owner.hwnd);
            let _ = EnableWindow(owner.hwnd(), false);
        }
        self
    }

    /// Those of programs have no such style, and only they count as covers.
    fn no_tool(self) -> Self {
        let style = (WS_EX_TOPMOST | WS_EX_NOACTIVATE).0 as isize;
        // SAFETY: our own window.
        unsafe { SetWindowLongPtrW(self.hwnd(), GWL_EXSTYLE, style) };
        self
    }
}

impl Drop for Painted {
    fn drop(&mut self) {
        self.close();
    }
}

fn blank() -> Picture {
    Picture::new(1, 1).unwrap()
}

/// How large the window is on the screen.
fn size(window: &Painted) -> (u32, u32) {
    let seen = frame(window.hwnd()).unwrap();
    let (w, h) = (seen.right - seen.left, seen.bottom - seen.top);
    (w as u32, h as u32)
}

/// The shade in the middle of a row near the top, which is on the screen even
/// if the window is taller than that.
fn shade(picture: &Picture) -> u8 {
    let (w, y) = (picture.width(), 20.min(picture.height() - 1));
    picture.bytes()[((y * w + w / 2) * 4) as usize]
}

/// Waits until the picture shows this; returns how long that took.
#[track_caller]
fn wait_for(view: &mut dyn WindowView, picture: &mut Picture, wanted: u8) -> Duration {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        let look = view.next(picture).unwrap();
        if look == Look::New && shade(picture) == wanted {
            return start.elapsed();
        }
    }
    panic!("{wanted} never came, the last was {}", shade(picture));
}

/// Runs `test` with every way to get pictures that works here.
fn each(test: impl Fn(&Painted, &mut dyn WindowView)) {
    // As Yoink has it: every pixel counts, whatever the scaling.
    // SAFETY: a plain setting of this process; fails when it is made already.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    for old in [false, true] {
        let window = Painted::open((200, 150), (400, 300), old);
        match Captured::new(window.hwnd(), None) {
            Ok(mut view) => test(&window, &mut view),
            Err(gone) => println!("not with Windows' own capture here: {gone}"),
        }
        println!("the other way, old: {old}");
        let window = Painted::open((200, 150), (400, 300), old);
        test(&window, &mut Asked::new(window.hwnd()).unwrap());
    }
}

/// All of it, up to the last corner: Windows shows an old one larger than it paints
/// itself.
#[test]
#[ignore = "opens windows"]
fn a_window_fills_its_picture() {
    each(|window, view| {
        let mut picture = blank();
        window.show(200);
        wait_for(view, &mut picture, 200);
        assert_eq!((picture.width(), picture.height()), size(window));
        let (w, h) = (picture.width(), picture.height());
        // Its lower corners may be round.
        let at = |x: u32, y: u32| picture.bytes()[((y * w + x) * 4) as usize];
        assert_eq!((at(w - 20, h - 2), at(w - 2, h - 20)), (200, 200));
    });
}

#[test]
#[ignore = "opens windows"]
fn every_change_arrives() {
    each(|window, view| {
        let mut picture = blank();
        let mut took = Vec::new();
        for shade in 1..60 {
            window.show(shade * 4);
            took.push(wait_for(view, &mut picture, shade * 4));
        }
        assert_eq!((picture.width(), picture.height()), size(window));
        took.sort();
        println!(
            "median {:?}, longest {:?}",
            took[took.len() / 2],
            took.last()
        );
        assert!(took[took.len() / 2] < Duration::from_millis(60));
    });
}

/// However fast it changes, and whether or not anyone looks: the last state
/// is not lost. After that there is nothing new.
#[test]
#[ignore = "opens windows"]
fn the_last_change_is_never_lost() {
    each(|window, view| {
        let mut picture = blank();
        for round in 0..10 {
            for shade in 0..50 {
                window.show(shade);
            }
            window.show(100 + round);
            std::thread::sleep(Duration::from_millis(u64::from(round) * 10));
            wait_for(view, &mut picture, 100 + round);
        }
        let start = Instant::now();
        while view.next(&mut picture).unwrap() == Look::New {
            assert_eq!(shade(&picture), 109);
            assert!(start.elapsed() < Duration::from_secs(1), "it never rests");
        }
        assert_eq!(view.next(&mut picture).unwrap(), Look::Same);
        assert!(start.elapsed() < PATIENCE * 6);
    });
}

#[test]
#[ignore = "opens windows"]
fn diag_capture() {
    use windows::Win32::UI::WindowsAndMessaging::{WS_EX_APPWINDOW, WS_OVERLAPPEDWINDOW, WS_VISIBLE};
    // SAFETY: a plain setting of this process; fails when it is made already.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let tool = Painted::new(200, 150, 400, 300);
    let plain = Painted::new(300, 250, 400, 300).no_tool();
    // SAFETY: a window of a class that Windows has.
    let usual = unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW, w!("STATIC"), w!("Usual"), WS_OVERLAPPEDWINDOW | WS_VISIBLE, 100, 100, 500, 400, None, None, None, None,
        )
    }
    .unwrap();
    for round in 0..4 {
        for (name, hwnd) in [("tool", tool.hwnd()), ("plain", plain.hwnd()), ("usual", usual)] {
            println!("round {round}, {name}:");
            println!("   works: {}", Captured::new(hwnd, None).is_ok());
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(700) {
            let mut msg = MSG::default();
            // SAFETY: a live variable; the messages of this thread.
            unsafe {
                while windows::Win32::UI::WindowsAndMessaging::PeekMessageW(&mut msg, None, 0, 0, windows::Win32::UI::WindowsAndMessaging::PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// They share one graphics card, and nobody gets the picture of another.
#[test]
#[ignore = "opens windows"]
fn many_at_the_same_time_get_their_own_pictures() {
    const WINDOWS: u8 = 6;
    const SHADES: u8 = 40;
    // SAFETY: a plain setting of this process; fails when it is made already.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let work = |n: u8| {
        let (column, row) = (i32::from(n % 3), i32::from(n / 3));
        let window = Painted::new(20 + column * 300, 20 + row * 250, 260, 200);
        let mut view = view(window.hwnd()).unwrap();
        let (mut picture, mut took) = (blank(), Vec::new());
        // Each has shades of its own.
        let mine = 1 + n * SHADES..1 + (n + 1) * SHADES;
        for wanted in (0..5).flat_map(|_| mine.clone()) {
            window.show(wanted);
            let start = Instant::now();
            loop {
                if view.next(&mut picture).unwrap() == Look::New {
                    let seen = shade(&picture);
                    // Before its first colour it was black.
                    assert!(seen == 0 || mine.contains(&seen), "{n} got {seen}");
                    if seen == wanted {
                        break;
                    }
                }
                assert!(start.elapsed() < Duration::from_secs(2), "{n}: no {wanted}");
            }
            took.push(start.elapsed());
        }
        took.sort();
        println!(
            "{n}: median {:?}, longest {:?}",
            took[took.len() / 2],
            took.last()
        );
    };
    std::thread::scope(|scope| {
        for n in 0..WINDOWS {
            scope.spawn(move || work(n));
        }
    });
}

#[test]
#[ignore = "opens windows"]
fn a_new_size_is_followed() {
    each(|window, view| {
        let mut picture = blank();
        window.show(50);
        wait_for(view, &mut picture, 50);
        // The last one is larger than any screen.
        for (n, (w, h)) in [(640, 480), (150, 700), (400, 300), (300, 5_000)]
            .into_iter()
            .enumerate()
        {
            let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
            // SAFETY: our own window.
            unsafe { SetWindowPos(window.hwnd(), None, 0, 0, w, h, flags) }.unwrap();
            let shade = 60 + n as u8;
            window.show(shade);
            wait_for(view, &mut picture, shade);
            let start = Instant::now();
            while (picture.width(), picture.height()) != size(window) {
                assert!(start.elapsed() < Duration::from_secs(1), "{picture:?}");
                view.next(&mut picture).unwrap();
            }
        }
    });
}

#[test]
#[ignore = "opens windows"]
fn a_covered_window_goes_on() {
    each(|window, view| {
        // Of another program: Windows takes one of the same for a menu.
        let this = std::env::current_exe().unwrap();
        let mut cover = std::process::Command::new(this)
            .args(["--ignored", "--exact", "showing::tests::cover_for_a_moment"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let mut picture = blank();
        for shade in [10, 20, 30] {
            window.show(shade);
            wait_for(view, &mut picture, shade);
        }
        cover.wait().unwrap();
    });
}

/// The other program of the test above.
#[test]
#[ignore = "opens windows"]
fn cover_for_a_moment() {
    let cover = Painted::new(100, 50, 700, 600);
    cover.show(255);
    std::thread::sleep(Duration::from_millis(1_200));
}

#[test]
#[ignore = "opens windows"]
fn a_minimised_window_says_so() {
    each(|window, view| {
        let mut picture = blank();
        window.show(70);
        wait_for(view, &mut picture, 70);
        // SAFETY: our own window.
        let _ = unsafe { ShowWindow(window.hwnd(), SW_SHOWMINNOACTIVE) };
        let start = Instant::now();
        while view.next(&mut picture).unwrap() != Look::Minimized {
            assert!(start.elapsed() < Duration::from_secs(2));
        }
        // SAFETY: as above.
        let _ = unsafe { ShowWindow(window.hwnd(), SW_SHOWNOACTIVATE) };
        window.show(80);
        // Nobody wants to see how small it was in the taskbar.
        while shade(&picture) != 80 {
            if view.next(&mut picture).unwrap() == Look::New {
                assert_eq!((picture.width(), picture.height()), size(window));
            }
            assert!(start.elapsed() < Duration::from_secs(4), "not back");
        }
    });
}

/// The same for one that comes back again and again.
#[test]
#[ignore = "opens windows"]
fn a_window_from_the_taskbar_is_never_tiny() {
    each(|window, view| {
        let full = size(window);
        let mut picture = blank();
        for round in 1..=12u8 {
            // SAFETY: our own window.
            let _ = unsafe { ShowWindow(window.hwnd(), SW_SHOWMINNOACTIVE) };
            std::thread::sleep(Duration::from_millis(u64::from(round) * 13));
            // SAFETY: as above.
            let _ = unsafe { ShowWindow(window.hwnd(), SW_SHOWNOACTIVATE) };
            window.show(round * 20);
            let start = Instant::now();
            while shade(&picture) != round * 20 {
                if view.next(&mut picture).unwrap() == Look::New {
                    assert_eq!((picture.width(), picture.height()), full);
                }
                assert!(start.elapsed() < Duration::from_secs(2), "not back");
            }
        }
    });
}

#[test]
#[ignore = "opens windows"]
fn a_closed_window_ends_it() {
    each(|window, view| {
        let mut picture = blank();
        window.show(90);
        wait_for(view, &mut picture, 90);
        assert_eq!(view.title(), "Painted");
        window.close();
        let start = Instant::now();
        while view.next(&mut picture) != Err(WindowGone::Closed) {
            assert!(start.elapsed() < Duration::from_secs(1));
        }
    });
    let gone = Captured::new(HWND(1 as _), None).err();
    assert!(gone.is_some() && Asked::new(HWND(1 as _)).is_err());
}

/// A window that shows one of another PC, as the user has it on the screen.
struct Seen {
    stage: WinWindowStage,
    shown: Shown,
    title: HSTRING,
}

impl Seen {
    fn new(name: &str) -> Self {
        // SAFETY: as in `each`.
        let _ =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let stage = WinWindowStage::new().unwrap();
        let shown = stage.add(ShownId(7), name, "OTHER");
        let title = HSTRING::from(format!("{name} (OTHER)"));
        Self {
            stage,
            shown,
            title,
        }
    }

    fn hwnd(&self) -> Option<HWND> {
        // SAFETY: live strings.
        let hwnd = unsafe { FindWindowW(PANE, &self.title) }.ok()?;
        // SAFETY: a plain query.
        unsafe { IsWindowVisible(hwnd) }.as_bool().then_some(hwnd)
    }

    #[track_caller]
    fn wait(&self) -> HWND {
        let start = Instant::now();
        loop {
            if let Some(hwnd) = self.hwnd() {
                return hwnd;
            }
            assert!(start.elapsed() < Duration::from_secs(2), "no window");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Where the picture is on the screen, below the bar.
    fn picture(&self, hwnd: HWND) -> RECT {
        // SAFETY: plain queries.
        unsafe {
            let part = FindWindowExW(Some(hwnd), None, None, None).unwrap();
            let mut area = RECT::default();
            GetWindowRect(part, &mut area).unwrap();
            area
        }
    }
}

/// The colour on the screen at a place, as 0xBBGGRR.
fn on_screen(x: i32, y: i32) -> u32 {
    // SAFETY: the screen's own context, given back at once.
    unsafe {
        let dc = GetDC(None);
        let color = GetPixel(dc, x, y).0;
        ReleaseDC(None, dc);
        color
    }
}

/// Four fields, each with a colour of its own.
fn fields(width: u32, height: u32, shift: u8) -> Picture {
    let mut picture = Picture::new(width, height).unwrap();
    for (n, pixel) in picture
        .bytes_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        let (x, y) = (n as u32 % width, n as u32 / width);
        let field = u8::from(x * 2 >= width) + 2 * u8::from(y * 2 >= height);
        *pixel = [
            40 + field * 50 + shift,
            200 - field * 40,
            90 + field * 30,
            255,
        ];
    }
    picture
}

fn all_of(picture: &Picture) -> [Tile; 1] {
    let (width, height) = (picture.width(), picture.height());
    [Tile {
        x: 0,
        y: 0,
        width,
        height,
    }]
}

/// Waits until the four fields are on the screen, each in its place.
#[track_caller]
fn wait_fields(area: impl Fn() -> RECT, picture: &Picture) {
    let start = Instant::now();
    let (w, h) = (picture.width(), picture.height());
    loop {
        let on = area();
        let (wide, high) = (on.right - on.left, on.bottom - on.top);
        let wrong = [(1, 1), (3, 1), (1, 3), (3, 3)]
            .into_iter()
            .find_map(|(x, y)| {
                let seen = on_screen(on.left + wide * x / 4, on.top + high * y / 4);
                let at = ((h * y as u32 / 4 * w + w * x as u32 / 4) * 4) as usize;
                let [b, g, r] = [0, 1, 2].map(|n| u32::from(picture.bytes()[at + n]));
                let wanted = b << 16 | g << 8 | r;
                (seen != wanted)
                    .then(|| format!("{seen:06x} instead of {wanted:06x} at {x},{y} of {on:?}"))
            });
        let Some(wrong) = wrong else { return };
        assert!(start.elapsed() < Duration::from_secs(2), "{wrong}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Every picture is on the screen, pixel for pixel, also when its size changes
/// or only a part of it is new.
#[test]
#[ignore = "opens windows"]
fn a_picture_is_on_the_screen() {
    let seen = Seen::new("Fields");
    let first = fields(640, 400, 0);
    seen.shown.paint(&first, &all_of(&first));
    let hwnd = seen.wait();
    wait_fields(|| seen.picture(hwnd), &first);
    let at = seen.picture(hwnd);
    assert_eq!((at.right - at.left, at.bottom - at.top), (640, 400));
    // SAFETY: a plain query. Whoever is typing goes on typing.
    assert_ne!(unsafe { GetForegroundWindow() }, hwnd);

    // Only the first field is said to be different, so only that one changes.
    let second = fields(640, 400, 9);
    let part = Tile {
        x: 0,
        y: 0,
        width: 320,
        height: 200,
    };
    seen.shown.paint(&second, &[part]);
    let mut mixed = first.clone();
    for y in 0..200 {
        let row = y * 640 * 4..(y * 640 + 320) * 4;
        mixed.bytes_mut()[row.clone()].copy_from_slice(&second.bytes()[row]);
    }
    wait_fields(|| seen.picture(hwnd), &mixed);

    for size in [(900, 300), (300, 500), (640, 400)] {
        let next = fields(size.0, size.1, 20);
        seen.shown.paint(&next, &all_of(&next));
        wait_fields(|| seen.picture(hwnd), &next);
        let at = seen.picture(hwnd);
        assert_eq!(
            (at.right - at.left, at.bottom - at.top),
            (size.0 as i32, size.1 as i32)
        );
    }
}

/// The driver of a graphics card can begin anew at any time. The next picture
/// then brings all of it back, on either side.
#[test]
#[ignore = "opens windows"]
fn a_lost_graphics_card_costs_nothing() {
    let seen = Seen::new("Lost");
    let first = fields(500, 300, 0);
    seen.shown.paint(&first, &all_of(&first));
    let hwnd = seen.wait();
    wait_fields(|| seen.picture(hwnd), &first);
    seen.shown.lose_card();
    let second = fields(500, 300, 9);
    seen.shown.paint(&second, &[]);
    wait_fields(|| seen.picture(hwnd), &second);
    drop(seen);

    let window = Painted::new(200, 150, 400, 300);
    match Captured::new(window.hwnd(), None) {
        Ok(mut view) => {
            let mut picture = blank();
            for shade in [30, 60, 90] {
                window.show(shade);
                wait_for(&mut view, &mut picture, shade);
                view.lose_card();
                // Also when the window looks the same as before.
                wait_for(&mut view, &mut picture, shade);
            }
        }
        Err(gone) => println!("not with Windows' own capture here: {gone}"),
    }
}

/// Whatever the user does to the window, the picture keeps its proportions.
#[test]
#[ignore = "opens windows"]
fn the_picture_fits_the_window() {
    let seen = Seen::new("Fits");
    let picture = fields(640, 400, 0);
    seen.shown.paint(&picture, &all_of(&picture));
    let hwnd = seen.wait();
    let shape = |at: RECT| f64::from(at.right - at.left) / f64::from(at.bottom - at.top);
    for (w, h) in [(700, 700), (900, 300)] {
        // SAFETY: our own window.
        unsafe { SetWindowPos(hwnd, None, 60, 60, w, h, SWP_NOACTIVATE | SWP_NOZORDER) }.unwrap();
        wait_fields(|| seen.picture(hwnd), &picture);
        assert!((shape(seen.picture(hwnd)) - 1.6).abs() < 0.02);
    }
    // SAFETY: as above.
    let _ = unsafe { ShowWindow(hwnd, SW_MAXIMIZE) };
    wait_fields(|| seen.picture(hwnd), &picture);
    // It fills the screen, but for the bar.
    let (at, mut all) = (seen.picture(hwnd), RECT::default());
    // SAFETY: a live variable.
    unsafe { GetClientRect(hwnd, &mut all) }.unwrap();
    assert!(
        at.right - at.left == all.right || at.bottom - at.top >= all.bottom - 60,
        "{at:?}"
    );
    assert!((shape(at) - 1.6).abs() < 0.02);
}

/// While there is nothing to see, the window says why.
#[test]
#[ignore = "opens windows"]
fn it_says_why_there_is_no_picture() {
    let seen = Seen::new("Says");
    // Nobody has to wait for the first picture without knowing.
    let hwnd = seen.wait();
    let part = || {
        // SAFETY: plain queries.
        unsafe { IsWindowVisible(FindWindowExW(Some(hwnd), None, None, None).unwrap()) }.as_bool()
    };
    let wait_part = |visible: bool| {
        let start = Instant::now();
        while part() != visible {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    assert!(!part());
    let picture = fields(500, 300, 0);
    seen.shown.paint(&picture, &all_of(&picture));
    wait_part(true);
    for state in [ShownState::Minimized, ShownState::Away] {
        seen.shown.set_state(state);
        wait_part(false);
        seen.shown.set_state(ShownState::Live);
        wait_part(true);
        wait_fields(|| seen.picture(hwnd), &picture);
    }
}

/// "Send back", and what closes windows otherwise. It is out of sight at once,
/// and gone when the engine says so.
#[test]
#[ignore = "opens windows"]
fn sending_it_back_is_told() {
    for how in ["button", "closed"] {
        let seen = Seen::new("Back");
        let picture = fields(500, 300, 0);
        seen.shown.paint(&picture, &all_of(&picture));
        let hwnd = seen.wait();
        let mut all = RECT::default();
        // SAFETY: our own window; messages without pointers.
        unsafe {
            GetClientRect(hwnd, &mut all).unwrap();
            if how == "button" {
                let at = LPARAM(((8 << 16) | (all.right - 20)) as isize);
                SendMessageW(hwnd, WM_LBUTTONDOWN, None, Some(at));
                SendMessageW(hwnd, WM_LBUTTONUP, None, Some(at));
            } else {
                SendMessageW(hwnd, WM_CLOSE, None, None);
            }
        }
        assert_eq!(
            seen.stage.events().recv_blocking(),
            Ok(ShownEvent::Closed(ShownId(7)))
        );
        assert!(seen.hwnd().is_none(), "still in sight");
        seen.shown.close();
        let start = Instant::now();
        // SAFETY: a plain query.
        while unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            assert!(start.elapsed() < Duration::from_secs(1));
        }
        // Nobody minds a picture that comes late.
        seen.shown.paint(&picture, &all_of(&picture));
    }
}

/// A picture as small as a minimised window, or larger than the screen, only
/// counts while it is there. After it the window is again where and as large as
/// its user wants it.
#[test]
#[ignore = "opens windows"]
fn it_finds_back_to_its_place() {
    let seen = Seen::new("Place");
    let usual = fields(640, 400, 0);
    let show = |picture: &Picture| seen.shown.paint(picture, &all_of(picture));
    show(&usual);
    let hwnd = seen.wait();
    let at = || {
        let at = seen.picture(hwnd);
        (at.left, at.top, at.right - at.left, at.bottom - at.top)
    };
    wait_fields(|| seen.picture(hwnd), &usual);
    for wide in [640, 320] {
        if wide != at().2 {
            // The user drags its corner, and Windows asks what may be.
            let mut all = RECT::default();
            // SAFETY: our own window, and a live rectangle.
            unsafe {
                GetWindowRect(hwnd, &mut all).unwrap();
                all.right -= 320;
                let (edge, to) = (WPARAM(WMSZ_BOTTOMRIGHT as usize), &raw mut all);
                SendMessageW(hwnd, WM_SIZING, Some(edge), Some(LPARAM(to as isize)));
                let (w, h) = (all.right - all.left, all.bottom - all.top);
                SetWindowPos(hwnd, None, all.left, all.top, w, h, SWP_NOACTIVATE).unwrap();
            }
        }
        let before = at();
        assert_eq!((before.2, before.3), (wide, wide * 400 / 640));
        for (w, h) in [(160, 28), (4_000, 2_500), (144, 20)] {
            let other = fields(w, h, 20);
            show(&other);
            wait_fields(|| seen.picture(hwnd), &other);
            show(&usual);
            wait_fields(|| seen.picture(hwnd), &usual);
            soon("as before", || at() == before);
        }
    }
}

/// Waits until this is so.
#[track_caller]
fn soon(what: &str, is: impl Fn() -> bool) {
    let start = Instant::now();
    while !is() {
        assert!(start.elapsed() < Duration::from_secs(2), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The mouse does not get beyond the screen, though the picture has all of the
/// window. A click there brings the window in, and nothing else does.
#[test]
#[ignore = "opens windows"]
fn a_window_beyond_the_screen_comes_in() {
    // SAFETY: a plain setting, and a plain query of the size of the screen.
    let (wide, high) = unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
    };
    let windows = WinWindowCatalog;
    let window = Painted::new(wide - 150, high - 100, 400, 300);
    let id = WindowId(window.hwnd().0 as u64);
    let place = |x: i32, y: i32| {
        let PxPoint { x: left, y: top } = windows.frame(id).unwrap().corner;
        PxPoint {
            x: left + x,
            y: top + y,
        }
    };
    let before = place(0, 0);
    windows.bring_to_front(id, Some(place(50, 50)));
    soon("in front", || windows.mouse_reaches(id, place(50, 50)));
    windows.bring_to_front(id, None);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(place(0, 0), before);
    assert!(!windows.mouse_reaches(id, place(390, 50)));
    windows.bring_to_front(id, Some(place(390, 290)));
    soon("on the screen", || {
        windows.mouse_reaches(id, place(390, 290))
    });
    let frame = windows.frame(id).unwrap();
    assert_eq!((frame.width, frame.height), (400, 300));
    assert_eq!(frame.corner.x, wide - 400);
    // It may be higher because of the taskbar.
    assert!(frame.corner.y <= high - 300 && frame.corner.y > high - 500);
}

/// A window is covered when nothing of it is in sight, whatever lies on it.
#[test]
#[ignore = "opens windows"]
fn a_window_knows_that_it_is_covered() {
    let covered = |window: &Painted| {
        let hwnd = window.hwnd();
        is_covered(hwnd, frame(hwnd).unwrap())
    };
    let window = Painted::new(300, 200, 400, 300);
    let left = Painted::new(290, 190, 210, 320).no_tool();
    assert!(!covered(&window));
    let right = Painted::new(500, 190, 190, 320).no_tool();
    assert!(!covered(&window), "ten columns are left");
    // SAFETY: our own window.
    unsafe { SetWindowPos(right.hwnd(), None, 500, 190, 300, 320, SWP_NOACTIVATE) }.unwrap();
    soon("covered", || covered(&window));
    // What lies below does not matter.
    assert!(!covered(&left) && !covered(&right));
    WinWindowCatalog.bring_to_front(WindowId(window.hwnd as u64), None);
    soon("in front", || !covered(&window));
}

/// A dialog belongs to its window, and is said when it is not in the picture.
#[test]
#[ignore = "opens windows"]
fn a_dialog_is_used_or_said() {
    let windows = WinWindowCatalog;
    let window = Painted::new(300, 200, 400, 300);
    let id = WindowId(window.hwnd as u64);
    assert_eq!(windows.hitch(id), None);
    let dialog = Painted::new(350, 250, 200, 100).ask_for(&window);
    windows.bring_to_front(WindowId(dialog.hwnd as u64), None);
    let at = PxPoint { x: 400, y: 300 };
    soon("in front", || windows.mouse_reaches(id, at));
    soon("the keys too", || windows.keys_reach(id));
    assert_eq!(windows.hitch(id), None, "it is in the picture");
    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
    // SAFETY: our own window.
    unsafe { SetWindowPos(dialog.hwnd(), None, 600, 250, 200, 100, flags) }.unwrap();
    soon("said", || windows.hitch(id) == Some(Hitch::Dialog));
    drop(dialog);
    // SAFETY: as above.
    let _ = unsafe { EnableWindow(window.hwnd(), true) };
    soon("done", || windows.hitch(id).is_none());
}

/// The shade at some places of the picture.
fn shades<const N: usize>(picture: &Picture, places: [(u32, u32); N]) -> [u8; N] {
    places.map(|(x, y)| picture.bytes()[((y * picture.width() + x) * 4) as usize])
}

/// Waits until the picture of all that belongs to a window has these shades, and
/// says how long that took.
#[track_caller]
fn wait_shades<const N: usize>(
    view: &mut dyn WindowView,
    picture: &mut Picture,
    places: [(u32, u32); N],
    wanted: [u8; N],
) -> Duration {
    let start = Instant::now();
    loop {
        view.next(picture).unwrap();
        let now = shades(picture, places);
        if now == wanted {
            return start.elapsed();
        }
        assert!(start.elapsed() < Duration::from_secs(2), "{now:?}");
    }
}

/// A dialog is in the picture as far as it lies in the window, wherever it goes,
/// and what is below it goes on.
#[test]
#[ignore = "opens windows"]
fn a_dialog_is_in_the_picture() {
    // SAFETY: as in `each`.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let window = Painted::new(300, 200, 400, 300);
    window.show(200);
    let (mut view, mut picture) = (view(window.hwnd()).unwrap(), blank());
    let places = [(10, 10), (290, 150), (310, 150), (390, 150)];
    wait_shades(&mut *view, &mut picture, places, [200; 4]);

    let dialog = Painted::new(600, 300, 200, 100).ask_for(&window);
    dialog.show(50);
    let took = wait_shades(&mut *view, &mut picture, places, [200, 200, 50, 50]);
    println!("a dialog comes after {took:?}");
    assert_eq!((picture.width(), picture.height()), (400, 300));
    assert!(!view.can_film(), "a film has none");
    dialog.show(90);
    let took = wait_shades(&mut *view, &mut picture, places, [200, 200, 90, 90]);
    println!("it changes after {took:?}");
    window.show(180);
    wait_shades(&mut *view, &mut picture, places, [180, 180, 90, 90]);
    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
    // SAFETY: our own window.
    unsafe { SetWindowPos(dialog.hwnd(), None, 580, 300, 60, 100, flags) }.unwrap();
    wait_shades(&mut *view, &mut picture, places, [180, 90, 90, 180]);
    drop(dialog);
    let took = wait_shades(&mut *view, &mut picture, places, [180; 4]);
    println!("it goes after {took:?}");
    let start = Instant::now();
    while view.next(&mut picture).unwrap() == Look::New {
        assert!(start.elapsed() < Duration::from_secs(1), "it never rests");
    }
}

/// A menu that nobody owns belongs to the window it was opened in, and not to
/// others.
#[test]
#[ignore = "opens windows"]
fn a_menu_is_in_the_picture() {
    // SAFETY: as in `each`.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let window = Painted::new(300, 200, 400, 300);
    let other = Painted::new(320, 220, 400, 300);
    window.show(0);
    let (mut view, mut picture) = (view(window.hwnd()).unwrap(), blank());
    // Menus are light.
    let places = [(20, 20), (108, 108)];
    wait_shades(&mut *view, &mut picture, places, [0; 2]);
    for round in 0..3 {
        let start = Instant::now();
        let menu = window.open_menu(400, 300);
        assert_eq!(family(window.hwnd()), [menu]);
        assert_eq!(family(other.hwnd()), []);
        loop {
            view.next(&mut picture).unwrap();
            let [beside, inside] = shades(&picture, places);
            assert_eq!(beside, 0);
            if inside > 150 {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(2), "{inside}");
        }
        println!("menu {round} is there after {:?}", start.elapsed());
        window.close_menu();
        let took = wait_shades(&mut *view, &mut picture, places, [0; 2]);
        println!("  and gone after {took:?}");
    }
}

/// Many programs only hide their window when it is closed.
#[test]
#[ignore = "opens windows"]
fn a_hidden_window_is_closed() {
    let window = Painted::new(300, 200, 400, 300);
    window.show(80);
    let (mut view, mut picture) = (view(window.hwnd()).unwrap(), blank());
    wait_shades(&mut *view, &mut picture, [(20, 20)], [80]);
    // SAFETY: our own window.
    let _ = unsafe { ShowWindow(window.hwnd(), SW_HIDE) };
    let start = Instant::now();
    std::thread::sleep(Duration::from_millis(300));
    // SAFETY: as above.
    let _ = unsafe { ShowWindow(window.hwnd(), SW_SHOWNOACTIVATE) };
    window.show(90);
    wait_shades(&mut *view, &mut picture, [(20, 20)], [90]);
    // SAFETY: as above.
    let _ = unsafe { ShowWindow(window.hwnd(), SW_HIDE) };
    while view.next(&mut picture).is_ok() {
        assert!(start.elapsed() < Duration::from_secs(5), "still there");
    }
    assert_eq!(view.next(&mut picture), Err(WindowGone::Closed));
}

/// Input for a window only gets there where nothing else lies on it. It comes to
/// the front when that is wanted, also from the taskbar.
#[test]
#[ignore = "opens windows"]
fn only_what_lies_on_top_is_reached() {
    let window = Painted::new(200, 150, 400, 300);
    let id = WindowId(window.hwnd().0 as u64);
    let windows = WinWindowCatalog;
    let frame = windows.frame(id).unwrap();
    assert_eq!((frame.width as u32, frame.height as u32), size(&window));
    let place = |x: i32, y: i32| PxPoint {
        x: frame.corner.x + x,
        y: frame.corner.y + y,
    };
    let (left, right) = (place(40, 150), place(frame.width - 40, 150));
    windows.bring_to_front(id, None);
    soon("in front", || {
        windows.mouse_reaches(id, left) && windows.keys_reach(id)
    });

    // The other one lies on its right half.
    let other = Painted::new(400, 150, 400, 300);
    let other_id = WindowId(other.hwnd().0 as u64);
    windows.bring_to_front(other_id, None);
    soon("covered", || {
        !windows.mouse_reaches(id, right) && !windows.keys_reach(id)
    });
    assert!(windows.mouse_reaches(id, left));
    assert!(windows.mouse_reaches(other_id, right));
    windows.bring_to_front(id, None);
    soon("in front again", || {
        windows.mouse_reaches(id, right) && windows.keys_reach(id)
    });

    // SAFETY: our own window.
    let _ = unsafe { ShowWindow(window.hwnd(), SW_MINIMIZE) };
    soon("minimised", || windows.frame(id).is_none());
    windows.bring_to_front(id, None);
    soon("back", || {
        windows.frame(id) == Some(frame) && windows.mouse_reaches(id, right)
    });
    window.close();
    soon("gone", || {
        !windows.mouse_reaches(id, right) && !windows.keys_reach(id)
    });
    assert_eq!(windows.frame(id), None);
    // Nothing happens to one that is gone.
    windows.bring_to_front(id, None);
}

/// Whatever is done over the picture is told, with places in the picture and
/// not on the screen. What Windows needs itself is not.
#[test]
#[ignore = "opens windows"]
fn what_is_done_over_the_picture_is_told() {
    let seen = Seen::new("Touch");
    let picture = fields(500, 300, 0);
    seen.shown.paint(&picture, &all_of(&picture));
    let hwnd = seen.wait();
    wait_fields(|| seen.picture(hwnd), &picture);
    // SAFETY: a plain query.
    let part = unsafe { FindWindowExW(Some(hwnd), None, None, None) }.unwrap();
    let send = |msg: u32, w: usize, l: isize| {
        // SAFETY: a message without pointers to our own window.
        unsafe { SendMessageW(part, msg, Some(WPARAM(w)), Some(LPARAM(l))) };
    };
    let at = |x: i32, y: i32| (y as isize) << 16 | (x as isize & 0xFFFF);
    let events = seen.stage.events();
    // Whatever the focus does meanwhile is not what this is about.
    let told = || {
        let mut all = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                ShownEvent::Input(ShownId(7), ShownInput::Event(event)) => all.push(event),
                // Over there that is a movement as well.
                ShownEvent::Input(ShownId(7), ShownInput::Beside(PxPoint { x, y })) => {
                    all.push(InputEvent::MouseMove { x, y });
                }
                ShownEvent::Input(_, ShownInput::Focus | ShownInput::Release) => {}
                other => panic!("{other:?}"),
            }
        }
        all
    };
    let button = |button, down, (x, y): (i32, i32)| InputEvent::MouseButton { button, down, x, y };
    let key = |scan_code, vk, extended, down| InputEvent::Key {
        scan_code,
        vk,
        extended,
        down,
    };
    // Passing over it is nothing the other PC has to know.
    send(WM_MOUSEMOVE, 0, at(200, 200));
    assert_eq!(told(), []);
    send(WM_LBUTTONDOWN, 1, at(10, 20));
    send(WM_MOUSEMOVE, 1, at(30, 40));
    // The mouse is ours until the button is up, also beside the window.
    send(WM_MOUSEMOVE, 1, at(-60, 700));
    send(WM_LBUTTONUP, 0, at(499, 299));
    let (left, back) = (MouseButton::Left, MouseButton::X1);
    let wanted = [
        button(left, true, (10, 20)),
        InputEvent::MouseMove { x: 30, y: 40 },
        InputEvent::MouseMove { x: 0, y: 299 },
        button(left, false, (499, 299)),
    ];
    assert_eq!(told(), wanted);
    send(WM_XBUTTONDOWN, 1 << 16, at(5, 5));
    send(WM_XBUTTONUP, 1 << 16, at(5, 5));
    // For the wheel Windows says where that is on the screen.
    let on = seen.picture(hwnd);
    let there = at(on.left + 70, on.top + 80);
    send(WM_MOUSEWHEEL, (-120i16 as u16 as usize) << 16, there);
    send(WM_MOUSEHWHEEL, 30 << 16, there);
    let wanted = [
        button(back, true, (5, 5)),
        button(back, false, (5, 5)),
        InputEvent::MouseMove { x: 70, y: 80 },
        InputEvent::Wheel { dx: 0, dy: -120 },
        InputEvent::MouseMove { x: 70, y: 80 },
        InputEvent::Wheel { dx: 30, dy: 0 },
    ];
    assert_eq!(told(), wanted);

    // The key A, the right one of the two Enter keys, and Pause, whose scan code
    // is also the one of Num Lock.
    let up = 0xC000_0000u32 as isize;
    for (vk, scan) in [(0x41, 0x1E), (0x0D, 0x11C), (0x13, 0x45)] {
        send(WM_KEYDOWN, vk, scan << 16 | 1);
        send(WM_KEYUP, vk, scan << 16 | 1 | up);
    }
    let wanted = [
        key(0x1E, 0x41, false, true),
        key(0x1E, 0x41, false, false),
        key(0x1C, 0x0D, true, true),
        key(0x1C, 0x0D, true, false),
        key(0, 0x13, false, true),
        key(0, 0x13, false, false),
    ];
    assert_eq!(told(), wanted);
    // The Windows key, Print, louder: for this PC.
    for vk in [0x5B, 0x2C, 0xAF] {
        send(WM_KEYDOWN, vk, 1);
        send(WM_KEYUP, vk, up);
    }
    assert_eq!(told(), []);

    // Twice as large on the screen, the places in the picture stay the same.
    // SAFETY: our own window.
    unsafe { SetWindowPos(hwnd, None, 60, 60, 1016, 700, SWP_NOACTIVATE | SWP_NOZORDER) }.unwrap();
    wait_fields(|| seen.picture(hwnd), &picture);
    let now = seen.picture(hwnd);
    let _ = told();
    send(
        WM_MOUSEMOVE,
        0,
        at((now.right - now.left) / 2, (now.bottom - now.top) / 4),
    );
    assert_eq!(told(), [InputEvent::MouseMove { x: 250, y: 75 }]);

    // Alt+F4 is for this window.
    send(WM_SYSKEYDOWN, 0x73, 0x3E << 16 | 1 << 29 | 1);
    // If it really had the keyboard, it lets go of that first.
    let gone = ShownEvent::Input(ShownId(7), ShownInput::Release);
    let mut last = events.recv_blocking();
    if last == Ok(gone) {
        last = events.recv_blocking();
    }
    assert_eq!(last, Ok(ShownEvent::Closed(ShownId(7))));
}

/// Nothing may stay down over there when the window loses the focus, or when a
/// key goes up without a word to it. It can be asked back when it is minimised
/// there.
#[test]
#[ignore = "opens windows"]
fn it_lets_go_and_asks_back() {
    let seen = Seen::new("Release");
    let picture = fields(500, 300, 0);
    seen.shown.paint(&picture, &all_of(&picture));
    let hwnd = seen.wait();
    wait_fields(|| seen.picture(hwnd), &picture);
    // SAFETY: a plain query.
    let part = unsafe { FindWindowExW(Some(hwnd), None, None, None) }.unwrap();
    let events = seen.stage.events();
    let wait_told = |wanted: ShownInput| {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            match events.try_recv() {
                Ok(ShownEvent::Input(_, input)) if input == wanted => return,
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        panic!("never told: {wanted:?}");
    };
    // SAFETY: messages without pointers to our own window.
    unsafe {
        SendMessageW(
            part,
            WM_KEYDOWN,
            Some(WPARAM(0x41)),
            Some(LPARAM(0x1E << 16 | 1)),
        );
        // Nobody holds that key.
        wait_told(ShownInput::Event(InputEvent::Key {
            scan_code: 0x1E,
            vk: 0x41,
            extended: false,
            down: false,
        }));
        SendMessageW(part, WM_KILLFOCUS, None, None);
        wait_told(ShownInput::Release);
        // Another program takes the mouse in the middle of a click.
        SendMessageW(
            part,
            WM_LBUTTONDOWN,
            Some(WPARAM(1)),
            Some(LPARAM(5 << 16 | 5)),
        );
        SendMessageW(part, WM_CAPTURECHANGED, None, None);
        wait_told(ShownInput::Release);
        seen.shown.set_state(ShownState::Minimized);
        while IsWindowVisible(part).as_bool() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let below = LPARAM(200 << 16 | 200);
        SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(below));
        SendMessageW(hwnd, WM_LBUTTONUP, None, Some(below));
        wait_told(ShownInput::Restore);
    }
}

/// Whether two colours look the same after a film: it rounds a little.
fn close(a: u32, b: u32) -> bool {
    let part = |color: u32, n: u32| i64::from(color >> (n * 8) & 255);
    (0..3).all(|n| (part(a, n) - part(b, n)).abs() <= 12)
}

/// Waits until the window shows about this picture: in the middle of each of its
/// fields, near the lines between them, and at its edges.
#[track_caller]
fn wait_about(area: impl Fn() -> RECT, picture: &Picture) {
    let start = Instant::now();
    let (w, h) = (picture.width() as i32, picture.height() as i32);
    let columns = [2, w / 4, w / 2 - 6, w / 2 + 6, w * 3 / 4, w - 3];
    let rows = [2, h / 4, h / 2 - 6, h / 2 + 6, h * 3 / 4, h - 3];
    loop {
        let on = area();
        let places = columns.iter().flat_map(|x| rows.map(|y| (*x, y)));
        // The lower corners of a window are round.
        let corner = |x: i32, y: i32| y > h - 12 && (x < 12 || x > w - 12);
        let mut places = places.filter(|(x, y)| !corner(*x, *y));
        let wrong = places.find_map(|(x, y)| {
            let seen = on_screen(on.left + x, on.top + y);
            let at = ((y * w + x) * 4) as usize;
            let [b, g, r] = [0, 1, 2].map(|n| u32::from(picture.bytes()[at + n]));
            let wanted = b << 16 | g << 8 | r;
            (!close(seen, wanted))
                .then(|| format!("{seen:06x}, not {wanted:06x} at {x},{y} of {on:?}"))
        });
        let Some(wrong) = wrong else { return };
        assert!(start.elapsed() < Duration::from_secs(2), "{wrong}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A film shows what the pictures do, whatever their size: H.264 only knows even
/// ones. After it the exact picture is there again.
#[test]
#[ignore = "opens windows"]
fn a_film_is_on_the_screen() {
    let seen = Seen::new("Film");
    assert!(seen.shown.shows_films());
    for (width, height) in [(640, 400), (641, 401), (1001, 600), (300, 503)] {
        let mut maker = Maker::new(Card::get().unwrap(), (width, height)).unwrap();
        let exact = fields(width, height, 0);
        seen.shown.paint(&exact, &all_of(&exact));
        let hwnd = seen.wait();
        wait_fields(|| seen.picture(hwnd), &exact);
        // It leaves out what nobody can see, so each step is large.
        for (n, shift) in [0, 60, 10, 50, 20, 60, 0, 40].into_iter().enumerate() {
            let next = fields(width, height, shift);
            maker.look_at(&next).unwrap();
            let part = maker.next(n == 0).unwrap();
            assert_eq!((part.width, part.height), (width, height));
            assert!(seen.shown.play(&part), "part {n}");
            wait_about(|| seen.picture(hwnd), &next);
        }
        // Nothing has changed since, as far as the exact pictures go.
        seen.shown.paint(&exact, &[]);
        wait_fields(|| seen.picture(hwnd), &exact);
    }
}

/// Whoever has missed something cannot go on with a film. It begins anew when it
/// is asked to, without a new encoder.
#[test]
#[ignore = "opens windows"]
fn a_film_can_begin_anew() {
    let seen = Seen::new("Anew");
    let mut maker = Maker::new(Card::get().unwrap(), (500, 300)).unwrap();
    let mut film = |n: u8, anew: bool| {
        let next = fields(500, 300, n);
        maker.look_at(&next).unwrap();
        (maker.next(anew).unwrap(), next)
    };
    let (first, picture) = film(0, true);
    assert!(seen.shown.play(&first));
    let hwnd = seen.wait();
    wait_about(|| seen.picture(hwnd), &picture);
    seen.shown.lose_card();
    assert!(!seen.shown.play(&film(20, false).0));
    let (again, picture) = film(60, true);
    assert!(seen.shown.play(&again));
    wait_about(|| seen.picture(hwnd), &picture);
    // What is no film at all does no harm.
    let noise = FilmPart {
        bytes: (0..5_000u32).map(|n| (n * 31 % 251) as u8).collect(),
        ..again.clone()
    };
    assert!(!seen.shown.play(&noise));
    assert!(seen.shown.play(&again));
    wait_about(|| seen.picture(hwnd), &picture);
}

/// Both ways of taking pictures can be made into a film, and back. What the one
/// has given does not count for the other.
#[test]
#[ignore = "opens windows"]
fn a_window_becomes_a_film() {
    each(|window, view| {
        let mut picture = blank();
        window.show(10);
        wait_for(view, &mut picture, 10);
        let ready = |view: &mut dyn WindowView| {
            let start = Instant::now();
            while !view.can_film() {
                assert!(start.elapsed() < Duration::from_secs(3), "no encoder");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        ready(view);
        let seen = Seen::new("Filmed");
        for (n, shade) in [40, 80, 120, 160].into_iter().enumerate() {
            window.show(shade);
            let (start, shade) = (Instant::now(), u32::from(shade));
            loop {
                match view.next_as_film(n == 0).unwrap() {
                    FilmLook::Part(part) => assert!(seen.shown.play(&part)),
                    // It only has to come onto the screen.
                    FilmLook::Same => {}
                    other => panic!("{other:?} at {shade}"),
                }
                let on = seen.picture(seen.wait());
                let middle = on_screen((on.left + on.right) / 2, (on.top + on.bottom) / 2);
                if close(middle, shade << 16 | shade << 8 | shade) {
                    break;
                }
                let late = start.elapsed() > Duration::from_secs(2);
                assert!(!late, "{middle:06x}, not {shade}");
            }
        }
        while view.next_as_film(false) != Ok(FilmLook::Same) {}
        // The exact picture has not been given yet.
        assert_eq!(view.next(&mut picture), Ok(Look::New));
        assert_eq!(shade(&picture), 160);
    });
}
