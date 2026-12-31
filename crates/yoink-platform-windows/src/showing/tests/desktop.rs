//! What only a desktop with Explorer has. These do nothing elsewhere: it would be the
//! desktop of whoever sits at this PC.

use std::process::Command;

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GA_ROOT, GetAncestor, HWND_NOTOPMOST, SWP_NOSIZE, WindowFromPoint,
};
use yoink_platform::{AwayWindows as _, Return};

use super::away::{area_of, id, new, wait_arrived, widgets, window};
use super::*;
use crate::showing::unseen::is_unseen;

fn is_for_tests() -> bool {
    std::env::var_os("YOINK_TEST_CAPTURE").is_some()
}

/// Neither a tool nor above all others, but in front for now.
fn usual(window: Painted) -> Painted {
    let window = window.no_tool();
    let stay = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    // SAFETY: our own window.
    unsafe { SetWindowPos(window.hwnd(), Some(HWND_NOTOPMOST), 0, 0, 0, 0, stay) }.unwrap();
    window
}

fn gray(shade: u8) -> u32 {
    u32::from_le_bytes([shade, shade, shade, 0])
}

/// What the keys Windows+D do, there and back again.
fn show_desktop() {
    let ask = "(New-Object -ComObject Shell.Application).ToggleDesktop()";
    let mut shell = Command::new("powershell");
    let done = shell.args(["-NoProfile", "-Command", ask]).status();
    assert!(done.unwrap().success());
    std::thread::sleep(Duration::from_secs(1));
}

/// "Show desktop" is for the windows that are there. One that is away goes on, and its
/// widget stays.
#[test]
#[ignore = "opens windows"]
fn show_desktop_does_not_matter_to_it() {
    if !is_for_tests() {
        return;
    }
    let (here, window) = (usual(Painted::new(40, 40, 200, 150)), usual(window()));
    here.show(200);
    window.show(50);
    let (mut view, mut picture) = (view(window.hwnd()).unwrap(), blank());
    wait_shades(&mut *view, &mut picture, [(200, 150)], [50]);
    let mut away = new();
    away.leave(id(&window), "OTHER");
    let at = area_of(wait_arrived(1));
    let is_here = || on_screen(140, 110) == gray(200);
    soon("the one that stays", is_here);
    let tell = |when: &str| {
        // SAFETY: plain queries.
        let small = |w: &Painted| unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(w.hwnd()) }.as_bool();
        let (x, y) = ((at.left + at.right) / 2, (at.top + at.bottom) / 2);
        // SAFETY: as above.
        let there = unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) };
        println!("DIAG {when}: here {} small {} | away small {} unseen {} | widgets {} on top {}", is_here(), small(&here), small(&window), is_unseen(window.hwnd()), widgets().len(), widgets().first() == Some(&there));
    };
    tell("before");
    for round in 0..4u8 {
        show_desktop();
        tell(&format!("toggled {round}"));
        std::thread::sleep(Duration::from_secs(2));
        tell("  2 s later");
        let shade = 80 + 20 * round;
        window.show(shade);
        let start = Instant::now();
        let mut came = false;
        while !came && start.elapsed() < Duration::from_secs(2) { came = view.next(&mut picture).unwrap() == Look::New && super::shade(&picture) == shade; }
        println!("DIAG   its picture goes on: {came}");
    }
    let mut keys = super::away::injector();
    for round in 0..4u8 {
        use yoink_platform::{InputEvent, InputInjector as _};
        let key = |scan_code, vk, extended, down| InputEvent::Key { scan_code, vk, extended, down };
        for event in [key(0x5B, 0x5B, true, true), key(0x20, 0x44, false, true), key(0x20, 0x44, false, false), key(0x5B, 0x5B, true, false)] { let _ = keys.inject(&event); std::thread::sleep(Duration::from_millis(40)); }
        std::thread::sleep(Duration::from_secs(2));
        tell(&format!("keys {round}"));
    }
    away.come_back(id(&window), Return::OnTop);
    soon("back", || widgets().is_empty() && !is_unseen(window.hwnd()));
    soon("to be seen", || on_screen(500, 350) == gray(140));
}

/// Explorer can crash, and Windows starts it again: the taskbar goes and comes. The
/// window stays away, and its widget is where it was.
#[test]
#[ignore = "opens windows"]
fn explorer_may_start_anew() {
    if !is_for_tests() {
        return;
    }
    let window = usual(window());
    window.show(50);
    let (mut view, mut picture) = (view(window.hwnd()).unwrap(), blank());
    wait_shades(&mut *view, &mut picture, [(200, 150)], [50]);
    let mut away = new();
    away.leave(id(&window), "OTHER");
    let at = area_of(wait_arrived(1));
    let bar = || {
        // SAFETY: a plain query.
        let bar = unsafe { FindWindowW(w!("Shell_TrayWnd"), None) };
        bar.ok().map(|bar| bar.0 as isize)
    };
    let old = bar().unwrap();
    let ended = Command::new("taskkill")
        .args(["/f", "/im", "explorer.exe"])
        .status();
    assert!(ended.unwrap().success());
    let since = Instant::now();
    let mut asked = false;
    while bar().is_none_or(|bar| bar == old) {
        // Mostly Windows does that by itself.
        if !asked && since.elapsed() > Duration::from_secs(8) {
            let _ = Command::new("cmd").args(["/c", "start", "explorer"]).status();
            asked = true;
        }
        assert!(since.elapsed() < Duration::from_secs(40), "no taskbar");
        std::thread::sleep(Duration::from_millis(100));
    }
    println!(
        "a new taskbar after {:?}, asked for: {asked}",
        since.elapsed()
    );
    std::thread::sleep(Duration::from_secs(4));
    window.show(90);
    wait_shades(&mut *view, &mut picture, [(200, 150)], [90]);
    assert!(is_unseen(window.hwnd()));
    let all: Vec<RECT> = widgets().into_iter().map(area_of).collect();
    assert_eq!(all, [at]);
    away.come_back(id(&window), Return::OnTop);
    soon("back", || widgets().is_empty() && !is_unseen(window.hwnd()));
}

/// Without Yoink: what comes back at the second time?
#[test]
#[ignore = "opens windows"]
fn show_desktop_alone() {
    if !is_for_tests() {
        return;
    }
    let here = usual(Painted::new(40, 40, 200, 150));
    here.show(200);
    // SAFETY: a window of a class that Windows has.
    let plain = unsafe {
        CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!("Usual"), windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW | WS_VISIBLE, 300, 60, 300, 200, None, None, None, None)
    }
    .unwrap();
    let pump = |ms: u64| {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(ms) {
            let mut msg = MSG::default();
            // SAFETY: a live variable; the messages of this thread.
            unsafe { while windows::Win32::UI::WindowsAndMessaging::PeekMessageW(&mut msg, None, 0, 0, windows::Win32::UI::WindowsAndMessaging::PM_REMOVE).as_bool() { DispatchMessageW(&msg); } }
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    pump(1000);
    // SAFETY: plain queries.
    let top = |x, y| unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) };
    let tell = |when: &str| println!("ALONE {when}: popup {} | usual one {}", top(140, 110) == here.hwnd(), top(450, 160) == plain);
    tell("before");
    for round in 0..4u8 {
        let ask = "(New-Object -ComObject Shell.Application).ToggleDesktop()";
        let _ = Command::new("powershell").args(["-NoProfile", "-Command", ask]).status();
        pump(2000);
        tell(&format!("toggled {round}"));
    }
}
