//! Windows that leave the screen for their widgets.

use std::ffi::OsString;
use std::io::IsTerminal as _;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, GdiFlush, SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetWindowTextW, IsIconic, LWA_ALPHA, SPI_GETWORKAREA,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetLayeredWindowAttributes, SystemParametersInfoW,
    WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP,
};
use yoink_platform::{
    AwayEvent, AwayWindows as _, ForegroundState as _, InputEvent, InputInjector as _, MouseButton,
    Return, Used, WindowCatalog as _, WindowStage as _,
};

use super::*;
use crate::input::{WinForegroundState, WinInputInjector};
use crate::showing::asked::Asked;
use crate::showing::family::all_windows;
use crate::showing::unseen::is_unseen;
use crate::showing::veil::give_back_when_alone;
use crate::showing::widget::WinAwayWindows;

/// This program as the one that looks after windows that are out of sight.
fn guarded() -> Vec<OsString> {
    let this = std::env::current_exe().unwrap().into_os_string();
    let role = ["--ignored", "--exact", "showing::tests::away::guard"];
    [this].into_iter().chain(role.map(OsString::from)).collect()
}

/// That program. As one test among the others it has nothing to do.
#[test]
#[ignore = "opens windows"]
fn guard() {
    if !std::io::stdin().is_terminal() {
        give_back_when_alone();
    }
}

pub fn new() -> WinAwayWindows {
    // SAFETY: as in `each`.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    WinAwayWindows::new(guarded()).unwrap()
}

pub fn id(window: &Painted) -> WindowId {
    WindowId(window.hwnd as u64)
}

/// The windows of this kind, or only those that can be seen, the one in front
/// first.
pub fn of_kind(name: &str, seen: bool) -> Vec<HWND> {
    let mut all = all_windows();
    all.retain(|hwnd| {
        let mut class = [0u16; 64];
        // SAFETY: a live buffer that knows its length, and a plain query.
        let (len, visible) = unsafe {
            let len = GetClassNameW(*hwnd, &mut class).max(0) as usize;
            (len, IsWindowVisible(*hwnd).as_bool())
        };
        (visible || !seen) && String::from_utf16_lossy(&class[..len]) == name
    });
    all
}

pub fn widgets() -> Vec<HWND> {
    of_kind("Yoink.Widget", true)
}

pub fn area_of(hwnd: HWND) -> RECT {
    let mut area = RECT::default();
    // SAFETY: a live variable.
    unsafe { GetWindowRect(hwnd, &mut area) }.unwrap();
    area
}

/// The part of the first screen that windows may fill.
pub fn work_area() -> RECT {
    let mut area = RECT::default();
    let none = SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0);
    // SAFETY: a live variable of the type that is asked for.
    unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, Some((&raw mut area).cast()), none) }
        .unwrap();
    area
}

fn style(window: &Painted) -> WINDOW_EX_STYLE {
    // SAFETY: a plain query.
    WINDOW_EX_STYLE(unsafe { GetWindowLongPtrW(window.hwnd(), GWL_EXSTYLE) } as u32)
}

/// All that is on the screen in this area.
fn screen(at: RECT) -> Vec<u32> {
    let (w, h) = (at.right - at.left, at.bottom - at.top);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: a context and a bitmap of our own, freed at the end. Its pixels are
    // read before that.
    unsafe {
        let (from, dc) = (GetDC(None), CreateCompatibleDC(None));
        let mut bits = std::ptr::null_mut();
        let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0);
        let bitmap = bitmap.unwrap();
        let old = SelectObject(dc, bitmap.into());
        let _ = BitBlt(dc, 0, 0, w, h, Some(from), at.left, at.top, SRCCOPY);
        let _ = GdiFlush();
        let pixels = std::slice::from_raw_parts(bits.cast::<u32>(), (w * h) as usize).to_vec();
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        ReleaseDC(None, from);
        pixels
    }
}

/// How far apart two pictures of the screen are, of 255: the pixel that differs
/// most, but for a few.
fn apart(a: &[u32], b: &[u32]) -> i32 {
    let part = |c: u32, shift: u32| (c >> shift & 0xFF) as i32;
    let far = |(a, b): (&u32, &u32)| {
        let parts = [0, 8, 16].map(|shift| (part(*a, shift) - part(*b, shift)).abs());
        parts.into_iter().max().unwrap_or(0)
    };
    let mut all: Vec<i32> = a.iter().zip(b).map(far).collect();
    let few = all.len().saturating_sub(20);
    *all.select_nth_unstable(few).1
}

/// Whether they look the same. So little cannot be seen.
fn alike(a: &[u32], b: &[u32]) -> bool {
    apart(a, b) <= 2
}

/// Sends a mouse message to a window about this place on the screen.
fn mouse(hwnd: HWND, msg: u32, x: i32, y: i32) {
    let area = area_of(hwnd);
    let at = (y - area.top) << 16 | (x - area.left) & 0xFFFF;
    // SAFETY: a message without pointers.
    unsafe { SendMessageW(hwnd, msg, None, Some(LPARAM(at as isize))) };
}

const AT: RECT = RECT {
    left: 300,
    top: 200,
    right: 700,
    bottom: 500,
};

pub fn window() -> Painted {
    Painted::new(AT.left, AT.top, 400, 300)
}

/// Waits until a window is out of sight and its widget has arrived.
#[track_caller]
pub fn wait_arrived(count: usize) -> HWND {
    soon("a widget", || widgets().len() == count);
    let all = || -> Vec<RECT> { widgets().into_iter().map(area_of).collect() };
    soon("arrived", || {
        let before = all();
        std::thread::sleep(Duration::from_millis(60));
        before == all() && before.iter().all(|at| at.right - at.left < 390)
    });
    widgets()[0]
}

/// The button on a widget that is called this, or only if it can be seen.
pub fn button(name: &str, seen: bool) -> Option<HWND> {
    let mut all = of_kind("Yoink.Widget.Button", seen).into_iter();
    all.find(|hwnd| {
        let mut text = [0u16; 16];
        // SAFETY: a live buffer that knows its length.
        let len = unsafe { GetWindowTextW(*hwnd, &mut text) }.max(0) as usize;
        String::from_utf16_lossy(&text[..len]) == name
    })
}

/// Off the screen, though its picture goes on. The mouse goes through it, but
/// for as long as it is used over there. Afterwards it is as it was.
#[test]
#[ignore = "opens windows"]
fn a_window_leaves_and_comes_back() {
    let before = screen(AT);
    let window = window();
    window.show(50);
    let (mut view, mut picture) = (view(window.hwnd()).unwrap(), blank());
    wait_shades(&mut *view, &mut picture, [(200, 150)], [50]);
    let was = style(&window);
    let (windows, at) = (WinWindowCatalog, PxPoint { x: 500, y: 350 });
    let mut away = new();
    for round in 0..3u8 {
        let start = Instant::now();
        away.leave(id(&window), "DELTAX");
        soon("out of sight", || is_unseen(window.hwnd()));
        println!("out of sight after {:?}", start.elapsed());
        let widget = wait_arrived(1);
        println!("its widget is there after {:?}", start.elapsed());
        soon("nothing left", || alike(&screen(AT), &before));
        assert!(!windows.mouse_reaches(id(&window), at));
        assert_eq!(area_of(widget).right, work_area().right);
        for shade in [80, 120, 160 + round] {
            window.show(shade);
            wait_shades(&mut *view, &mut picture, [(200, 150)], [shade]);
        }

        away.set_used(id(&window), Used::All);
        soon("usable", || windows.mouse_reaches(id(&window), at));
        assert!(alike(&screen(AT), &before), "it can be seen");
        away.set_used(id(&window), Used::No);
        soon("no longer", || !windows.mouse_reaches(id(&window), at));

        let start = Instant::now();
        away.come_back(id(&window), Return::OnTop);
        soon("back", || widgets().is_empty());
        println!("back after {:?}", start.elapsed());
        let gray = u32::from_le_bytes([160 + round, 160 + round, 160 + round, 0]);
        assert_eq!(on_screen(500, 350), gray);
        assert!(!is_unseen(window.hwnd()));
        assert_eq!(style(&window), was);
        assert!(windows.mouse_reaches(id(&window), at));
    }
}

/// Modern programs draw their window without a surface that Windows knows. The
/// mouse goes through one of those as well, though its opacity does not matter
/// for that.
#[test]
#[ignore = "opens windows"]
fn the_mouse_goes_through_modern_windows() {
    let window = Painted::make(
        (AT.left, AT.top),
        (400, 300),
        false,
        WS_EX_NOREDIRECTIONBITMAP,
    );
    let (windows, at, was) = (WinWindowCatalog, PxPoint { x: 500, y: 350 }, style(&window));
    let reached = || windows.mouse_reaches(id(&window), at);
    soon("there", reached);
    let mut away = new();
    away.leave(id(&window), "DELTAX");
    wait_arrived(1);
    for _ in 0..3 {
        soon("not for the mouse", || !reached());
        away.set_used(id(&window), Used::All);
        soon("usable", reached);
        away.set_used(id(&window), Used::No);
    }
    away.come_back(id(&window), Return::OnTop);
    soon("back", || widgets().is_empty());
    assert!(reached());
    assert_eq!(style(&window), was);
}

/// Neither a menu nor a dialog of it is on the screen, but both are in its
/// picture. When it comes back, so does the dialog. Windows itself makes a menu
/// visible at the end of its fading in, so for a thousandth of a second or two it
/// may be there.
#[test]
#[ignore = "opens windows"]
fn what_it_opens_is_never_seen() {
    let around = RECT {
        left: AT.left - 40,
        top: AT.top - 40,
        right: AT.right + 160,
        bottom: AT.bottom + 80,
    };
    let before = screen(around);
    let window = window();
    window.show(0);
    let mut away = new();
    away.leave(id(&window), "DELTAX");
    wait_arrived(1);
    soon("nothing left", || alike(&screen(around), &before));

    let done = Arc::new(AtomicBool::new(false));
    let (stop, first) = (Arc::clone(&done), before.clone());
    let begun = Instant::now();
    let looker = std::thread::spawn(move || {
        let (mut looks, mut seen) = (0, 0);
        while !stop.load(Ordering::SeqCst) {
            looks += 1;
            let at = begun.elapsed();
            let far = apart(&screen(around), &first);
            if far > 2 {
                seen += 1;
                println!("  something is to be seen after {at:?}: {far} of 255");
            }
        }
        (looks, seen)
    });
    let (mut view, mut picture) = (view(window.hwnd()).unwrap(), blank());
    for used in [Used::No, Used::All, Used::Keys] {
        println!("used: {used:?}, {:?}", begun.elapsed());
        away.set_used(id(&window), used);
        for _ in 0..3 {
            window.open_menu(400, 300);
            // Until it has faded in, and a little longer.
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(350) {
                view.next(&mut picture).unwrap();
            }
            assert!(
                shades(&picture, [(108, 108)])[0] > 150,
                "it is in the picture"
            );
            window.close_menu();
            wait_shades(&mut *view, &mut picture, [(108, 108)], [0]);
        }
    }
    // One that is partly beside the window, made by the same thread as in most
    // programs: so it is known before it is there.
    println!("a dialog, {:?}", begun.elapsed());
    let dialog = window.open_dialog(600, 300, 200, 100);
    wait_shades(&mut *view, &mut picture, [(310, 150)], [255]);
    std::thread::sleep(Duration::from_millis(300));
    done.store(true, Ordering::SeqCst);
    let (looks, seen) = looker.join().unwrap();
    println!("looked {looks} times");
    assert!(seen * 50 <= looks, "seen in {seen} of {looks} looks");
    away.come_back(id(&window), Return::OnTop);
    soon("both are back", || {
        on_screen(320, 220) == 0 && on_screen(700, 350) == 0xFF_FFFF
    });
    assert!(!is_unseen(dialog));
}

/// Nobody can see what is typed in a window that is out of sight: the keyboard
/// goes to the next one. When it comes to the front all the same, that is told.
#[test]
#[ignore = "opens windows"]
fn the_keyboard_goes_to_the_next_window() {
    let windows = WinWindowCatalog;
    let next = Painted::new(600, 400, 400, 300).no_tool();
    let window = window().no_tool();
    windows.bring_to_front(id(&next), None);
    soon("in front", || windows.keys_reach(id(&next)));
    windows.bring_to_front(id(&window), None);
    soon("in front", || windows.keys_reach(id(&window)));
    let mut away = new();
    let events = away.events();
    away.leave(id(&window), "DELTAX");
    soon("the next one", || windows.keys_reach(id(&next)));
    assert_eq!(events.try_recv(), Ok(AwayEvent::Left(id(&window))));
    assert!(events.try_recv().is_err());

    // While it is used it has the keyboard, and then no longer.
    away.set_used(id(&window), Used::All);
    windows.bring_to_front(id(&window), None);
    soon("used", || windows.keys_reach(id(&window)));
    // Also when it is back and leaves once more meanwhile.
    away.come_back(id(&window), Return::OnTop);
    away.leave(id(&window), "DELTAX");
    soon("away again", || {
        is_unseen(window.hwnd()) && windows.keys_reach(id(&window))
    });
    away.set_used(id(&window), Used::No);
    soon("as before", || windows.keys_reach(id(&next)));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(events.try_recv(), Ok(AwayEvent::Left(id(&window))));
    assert!(events.try_recv().is_err());

    windows.bring_to_front(id(&window), None);
    soon("told", || {
        events.try_recv() == Ok(AwayEvent::InFront(id(&window)))
    });
    away.come_back(id(&window), Return::InFront);
    soon("back", || widgets().is_empty());
    assert!(windows.keys_reach(id(&window)));
}

/// Whatever its program does, it stays out of sight and goes on drawing.
#[test]
#[ignore = "opens windows"]
fn a_program_cannot_show_itself_by_accident() {
    let window = window();
    window.show(50);
    let mut away = new();
    away.leave(id(&window), "DELTAX");
    wait_arrived(1);
    let hidden = |window: &Painted| {
        // SAFETY: a plain query.
        let minimized = unsafe { IsIconic(window.hwnd()) }.as_bool();
        is_unseen(window.hwnd()) && !minimized && on_screen(500, 350) != 0x32_3232
    };
    // SAFETY: our own window.
    unsafe {
        SetLayeredWindowAttributes(window.hwnd(), COLORREF(0), 255, LWA_ALPHA).unwrap();
        soon("hidden again", || hidden(&window));
        let bare = style(&window) & !WS_EX_LAYERED;
        SetWindowLongPtrW(window.hwnd(), GWL_EXSTYLE, bare.0 as isize);
        soon("and again", || hidden(&window));
        let _ = ShowWindow(window.hwnd(), SW_SHOWMINNOACTIVE);
        soon("and from the taskbar", || hidden(&window));
    }
    away.come_back(id(&window), Return::OnTop);
    soon("back", || on_screen(500, 350) == 0x32_3232);
}

/// Whoever uses it from afar has minimised it: that is said, and it goes on drawing. When
/// its program does so, nobody has to know.
#[test]
#[ignore = "opens windows"]
fn it_says_that_it_was_minimised() {
    let window = window();
    window.show(50);
    let mut away = new();
    let events = away.events();
    away.leave(id(&window), "DELTAX");
    wait_arrived(1);
    // SAFETY: our own window.
    let minimize = || unsafe {
        let _ = ShowWindow(window.hwnd(), SW_MINIMIZE);
    };
    // SAFETY: a plain query.
    let minimized = || unsafe { IsIconic(window.hwnd()) }.as_bool();
    minimize();
    soon("and back", || !minimized() && is_unseen(window.hwnd()));
    std::thread::sleep(Duration::from_millis(100));
    let said = || std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    let wanted = AwayEvent::Minimized(id(&window));
    assert!(!said().contains(&wanted));
    for _ in 0..5 {
        away.set_used(id(&window), Used::All);
        std::thread::sleep(Duration::from_millis(50));
        minimize();
        soon("said", || said().contains(&wanted));
        soon("and back", || !minimized() && is_unseen(window.hwnd()));
        away.set_used(id(&window), Used::No);
    }
}

/// One from the taskbar draws as well, and goes back there.
#[test]
#[ignore = "opens windows"]
fn a_minimised_window_can_leave() {
    let window = window();
    window.show(50);
    // SAFETY: plain window calls about our own window.
    let minimized = || unsafe { IsIconic(window.hwnd()) }.as_bool();
    // SAFETY: as above.
    let _ = unsafe { ShowWindow(window.hwnd(), SW_SHOWMINNOACTIVE) };
    soon("minimised", minimized);
    let mut away = new();
    away.leave(id(&window), "DELTAX");
    wait_arrived(1);
    let (mut view, mut picture) = (view(window.hwnd()).unwrap(), blank());
    window.show(90);
    wait_shades(&mut *view, &mut picture, [(200, 150)], [90]);
    away.come_back(id(&window), Return::Behind);
    soon("back", || widgets().is_empty() && minimized());
    assert!(!is_unseen(window.hwnd()));
}

/// The icon brings the window back, and nothing else that is done to a widget.
#[test]
#[ignore = "opens windows"]
fn the_expand_icon_brings_it_back() {
    let window = window();
    window.show(50);
    let mut away = new();
    let events = away.events();
    away.leave(id(&window), "DELTAX");
    let widget = wait_arrived(1);
    let at = area_of(widget);
    let middle = POINT {
        x: (at.left + at.right) / 2,
        y: (at.top + at.bottom) / 2,
    };
    assert_eq!(
        of_kind("Yoink.Widget.Button", true),
        [],
        "only with the mouse"
    );
    // It is there, though not to be seen: nobody moves a real mouse here.
    let button = button("back", false).unwrap();
    let click = |hwnd: HWND, at: POINT, to: POINT| {
        mouse(hwnd, WM_LBUTTONDOWN, at.x, at.y);
        // The widget has the mouse from here on.
        mouse(widget, WM_MOUSEMOVE, to.x, to.y);
        mouse(widget, WM_LBUTTONUP, to.x, to.y);
    };
    let on_icon = POINT {
        x: at.right - 17,
        y: at.top + 52,
    };
    click(widget, middle, middle);
    // Taken at the icon and dragged away.
    click(button, on_icon, middle);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(events.try_recv(), Ok(AwayEvent::Left(id(&window))));
    // That only puts it somewhere else.
    assert!(matches!(events.try_recv(), Ok(AwayEvent::Placed(_))));
    assert!(events.try_recv().is_err());
    let moved = area_of(widget);
    let on_icon = POINT {
        x: on_icon.x + moved.left - at.left,
        y: on_icon.y + moved.top - at.top,
    };
    click(button, on_icon, on_icon);
    soon("wanted", || {
        events.try_recv() == Ok(AwayEvent::Wanted(id(&window)))
    });
}

/// It goes wherever it is dragged, sticks to an edge when it is near one, and
/// never leaves the screen.
#[test]
#[ignore = "opens windows"]
fn a_widget_is_dragged_and_sticks_to_an_edge() {
    let window = window();
    let mut away = new();
    away.leave(id(&window), "DELTAX");
    let widget = wait_arrived(1);
    let (work, at) = (work_area(), area_of(widget));
    let (wide, high) = (at.right - at.left, at.bottom - at.top);
    // It is held 60 pixels from its corner.
    let mut held = POINT {
        x: at.left + 60,
        y: at.top + 60,
    };
    mouse(widget, WM_LBUTTONDOWN, held.x, held.y);
    let mut drag = |x: i32, y: i32| {
        // As a hand does it, with many moves.
        for step in 1..=10 {
            let (x, y) = (
                held.x + (x + 60 - held.x) * step / 10,
                held.y + (y + 60 - held.y) * step / 10,
            );
            mouse(widget, WM_MOUSEMOVE, x, y);
        }
        held = POINT {
            x: x + 60,
            y: y + 60,
        };
        let at = area_of(widget);
        assert_eq!((at.right - at.left, at.bottom - at.top), (wide, high));
        (at.left, at.top)
    };
    let (right, bottom) = (work.right - wide, work.bottom - high);
    assert_eq!(drag(600, 350), (600, 350), "anywhere");
    assert_eq!(drag(work.left + 20, 350), (work.left, 350));
    assert_eq!(drag(right - 15, 360), (right, 360));
    assert_eq!(drag(right + 200, 300), (right, 300), "not beyond");
    assert_eq!(drag(right - 10, bottom - 12), (right, bottom), "a corner");
    assert_eq!(drag(500, work.top + 9), (500, work.top));
    assert_eq!(drag(610, 340), (610, 340), "and off again");
    mouse(widget, WM_LBUTTONUP, held.x, held.y);
    // It stays where it was left.
    std::thread::sleep(Duration::from_millis(400));
    let at = area_of(widget);
    assert_eq!((at.left, at.top), (610, 340));
}

/// There and back as fast as it can be told, in the middle of any flight. In the
/// end it is as it was told last.
#[test]
#[ignore = "opens windows"]
fn a_change_of_mind_does_no_harm() {
    let window = window();
    window.show(50);
    let was = style(&window);
    let mut away = new();
    for round in 0..60u64 {
        away.leave(id(&window), "DELTAX");
        std::thread::sleep(Duration::from_millis(round * 37 % 330));
        let used = [Used::All, Used::Keys, Used::No][round as usize / 2 % 3];
        away.set_used(id(&window), used);
        let how = [Return::InFront, Return::OnTop, Return::Behind][round as usize % 3];
        away.come_back(id(&window), how);
        std::thread::sleep(Duration::from_millis(round * 53 % 310));
    }
    soon("back", || {
        widgets().is_empty() && !is_unseen(window.hwnd()) && on_screen(500, 350) == 0x32_3232
    });
    assert_eq!(style(&window), was);
    away.leave(id(&window), "DELTAX");
    away.come_back(id(&window), Return::OnTop);
    away.leave(id(&window), "DELTAX");
    wait_arrived(1);
    soon("away", || {
        is_unseen(window.hwnd()) && on_screen(500, 350) != 0x32_3232
    });
}

/// When Yoink ends, all are back at once.
#[test]
#[ignore = "opens windows"]
fn all_come_back_when_yoink_ends() {
    let all = [window(), window(), Painted::new(350, 250, 300, 400)];
    let mut away = new();
    for (n, window) in all.iter().enumerate() {
        window.show(60 + n as u8);
        away.leave(id(window), "DELTAX");
    }
    wait_arrived(3);
    // One is closed meanwhile.
    all[1].close();
    let start = Instant::now();
    drop(away);
    println!("all back after {:?}", start.elapsed());
    assert_eq!(widgets(), []);
    assert!(!all.iter().any(|window| is_unseen(window.hwnd())));
    assert_eq!(on_screen(360, 260) & 0xFF, 62);
}

/// The other program of the test below: takes a window off the screen and waits
/// for its end.
#[test]
#[ignore = "opens windows"]
fn leaves_and_is_killed() {
    let Some(hwnd) = std::env::var("YOINK_LEAVES")
        .ok()
        .and_then(|h| h.parse().ok())
    else {
        return;
    };
    let mut away = new();
    away.leave(WindowId(hwnd), "DELTAX");
    std::thread::sleep(Duration::from_secs(20));
}

/// However Yoink ends, no window stays out of sight (I10).
#[test]
#[ignore = "opens windows"]
fn a_killed_yoink_leaves_nothing_unseen() {
    let window = window();
    window.show(50);
    let was = style(&window);
    let role = "showing::tests::away::leaves_and_is_killed";
    let mut yoink = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", role])
        .env("YOINK_LEAVES", window.hwnd.to_string())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    soon("out of sight", || is_unseen(window.hwnd()));
    std::thread::sleep(Duration::from_millis(300));
    yoink.kill().unwrap();
    let start = Instant::now();
    soon("back", || on_screen(500, 350) == 0x32_3232);
    println!("back {:?} after the end", start.elapsed());
    soon("as it was", || {
        !is_unseen(window.hwnd()) && style(&window) == was
    });
    yoink.wait().unwrap();
}

/// A mouse as the engine has it.
pub fn injector() -> WinInputInjector {
    let dir = std::env::temp_dir().join(format!("yoink-away-{}", std::process::id()));
    WinInputInjector::new(dir)
}

/// The middle of [`window`].
const MIDDLE: PxPoint = PxPoint {
    x: AT.left + 200,
    y: AT.top + 150,
};

/// Whoever begins to use a window with the wheel has it turned, though Windows sends the
/// wheel to what the screen shows, and there the window is not to be reached at first.
#[test]
#[ignore = "opens windows"]
fn the_wheel_gets_to_it_from_the_beginning() {
    let window = window();
    window.show(50);
    let mut away = new();
    away.leave(id(&window), "DELTAX");
    wait_arrived(1);
    let (mut mouse, windows) = (injector(), WinWindowCatalog);
    let PxPoint { x, y } = MIDDLE;
    for round in 0..25 {
        away.set_used(id(&window), Used::No);
        mouse.inject(&InputEvent::MouseMove { x: 5, y: 5 }).unwrap();
        std::thread::sleep(Duration::from_millis(50 + round));
        let before = WHEELS.load(Ordering::SeqCst);
        away.set_used(id(&window), Used::All);
        mouse.inject(&InputEvent::MouseMove { x, y }).unwrap();
        soon("the wheel gets there", || {
            windows.wheel_reaches(id(&window), MIDDLE)
        });
        let wheel = InputEvent::Wheel { dx: 0, dy: -120 };
        mouse.inject(&wheel).unwrap();
        soon("turned", || WHEELS.load(Ordering::SeqCst) == before + 1);
    }
}

/// Where a release goes is only decided when the program takes it, and until then the
/// mouse has to get to its window, though somebody else needs that now.
#[test]
#[ignore = "opens windows"]
fn a_busy_program_hears_of_the_release() {
    let window = window();
    window.show(50);
    let mut away = new();
    away.leave(id(&window), "DELTAX");
    wait_arrived(1);
    let (mut mouse, windows) = (injector(), WinWindowCatalog);
    let (button, PxPoint { x, y }) = (MouseButton::Left, MIDDLE);
    let press = |down| InputEvent::MouseButton { button, down, x, y };
    for round in 0..30 {
        away.set_used(id(&window), Used::All);
        mouse.inject(&InputEvent::MouseMove { x, y }).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        mouse.inject(&press(true)).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let before = RELEASES.load(Ordering::SeqCst);
        // SAFETY: a message of ours without pointers.
        unsafe { PostMessageW(Some(window.hwnd()), BUSY, WPARAM(round * 2), LPARAM(0)) }.unwrap();
        std::thread::sleep(Duration::from_millis(1));
        if round % 2 == 0 {
            mouse.inject(&press(false)).unwrap();
        } else {
            mouse.release_all();
        }
        let how = [Used::No, Used::Keys][round / 2 % 2];
        away.set_used(id(&window), how);
        soon("released", || RELEASES.load(Ordering::SeqCst) == before + 1);
        soon("closed", || !windows.mouse_reaches(id(&window), MIDDLE));
    }
}

/// Yoink's own windows are for the user of this PC alone. One of another PC that is shown
/// here is not one of them.
#[test]
#[ignore = "opens windows"]
fn only_yoinks_own_windows_are_yoink() {
    let (window, foreground) = (window(), WinForegroundState::new());
    window.show(50);
    assert!(foreground.yoink_has_mouse(MIDDLE));
    let beside = PxPoint {
        x: MIDDLE.x + 600,
        y: MIDDLE.y + 300,
    };
    assert!(!foreground.yoink_has_mouse(beside));
    drop(window);
    let seen = Seen::new("Not Yoink");
    let picture = fields(800, 500, 0);
    seen.shown.paint(&picture, &all_of(&picture));
    let at = area_of(seen.wait());
    let middle = PxPoint {
        x: (at.left + at.right) / 2,
        y: (at.top + at.bottom) / 2,
    };
    soon("its picture", || seen.stage.under(middle).is_some());
    assert!(!foreground.yoink_has_mouse(middle));
}

/// Without Windows' own capture a window has to be asked how it looks. One that is out of
/// sight and in which nothing happens is asked less and less often; as soon as something
/// does, or somebody uses it, as often as any.
#[test]
#[ignore = "opens windows"]
fn a_resting_window_costs_little() {
    let window = window();
    window.show(50);
    let mut away = new();
    away.leave(id(&window), "DELTAX");
    wait_arrived(1);
    let (mut asked, mut picture) = (Asked::new(window.hwnd()).unwrap(), blank());
    let mut times = |ms: u64| {
        let (start, before) = (Instant::now(), asked.times);
        while start.elapsed() < Duration::from_millis(ms) {
            asked.next(&mut picture).unwrap();
        }
        asked.times - before
    };
    let first = times(1_000);
    times(5_000);
    let later = times(1_000);
    println!("{first} times in the first second, {later} in the seventh");
    assert!(first > 12 && later <= 5);
    window.show(120);
    times(400);
    let busy = times(1_000);
    assert!(busy > 2 * later, "{busy}");
    times(5_000);
    away.set_used(id(&window), Used::All);
    let used = times(1_000);
    println!("{busy} after a change, {used} in use");
    assert!(used > 2 * later, "{used}");
}
