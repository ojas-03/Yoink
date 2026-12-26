//! With real windows, so they only run when asked to. Windows' own capture
//! needs the normal desktop; the other way works on every one.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, PAINTSTRUCT,
    UpdateWindow,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, DPI_AWARENESS_CONTEXT_UNAWARE,
    SetProcessDpiAwarenessContext, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetClientRect,
    GetMessageW, GetWindowLongPtrW, MSG, PostQuitMessage, RegisterClassW, SW_SHOWMINNOACTIVE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SendMessageW, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, WM_APP, WM_CLOSE, WM_DESTROY, WM_PAINT, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::w;
use yoink_media::Picture;
use yoink_platform::{Look, PATIENCE, WindowGone, WindowView};

use super::asked::Asked;
use super::captured::Captured;
use super::frame;

/// A window of one colour, on a thread of its own. It never takes the focus.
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
            WM_APP => {
                let _ = InvalidateRect(Some(hwnd), None, false);
                let _ = UpdateWindow(hwnd);
                LRESULT(0)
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
    fn open((x, y): (i32, i32), (width, height): (i32, i32), old: bool) -> Self {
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
                let style = WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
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
        match Captured::new(window.hwnd()) {
            Ok(mut view) => test(&window, &mut view),
            Err(gone) => println!("not with Windows' own capture here: {gone}"),
        }
        println!("the other way, old: {old}");
        let window = Painted::open((200, 150), (400, 300), old);
        test(&window, &mut Asked::new(window.hwnd()).unwrap());
    }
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
        wait_for(view, &mut picture, 80);
        assert_eq!((picture.width(), picture.height()), size(window));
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
    let gone = Captured::new(HWND(1 as _)).err();
    assert!(gone.is_some() && Asked::new(HWND(1 as _)).is_err());
}
