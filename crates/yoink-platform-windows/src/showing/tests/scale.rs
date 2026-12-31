//! Windows take the scale and the room of the screen that they are shown on.

use windows::Win32::UI::WindowsAndMessaging::{
    HWND_TOP, IsZoomed, SW_RESTORE, WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE, WMSZ_RIGHT,
};
use yoink_platform::{AwayWindows as _, Return, WindowScale};

use super::away::{area_of, id, new, wait_arrived, widgets, work_area};
use super::*;
use crate::showing::hold::dpi_of_screen;
use crate::showing::unseen::is_unseen;

fn size(at: RECT) -> (i32, i32) {
    (at.right - at.left, at.bottom - at.top)
}

/// How large things are here.
fn here() -> f64 {
    // SAFETY: a plain query.
    f64::from(dpi_of_screen(unsafe { GetForegroundWindow() }))
}

fn times((w, h): (u32, u32), scale: f64) -> (i32, i32) {
    let side = |side: u32| (f64::from(side) * scale).round() as i32;
    (side(w), side(h))
}

fn scale(dpi: u32, sizable: bool, whole: bool) -> WindowScale {
    WindowScale {
        dpi,
        sizable,
        whole,
    }
}

/// A window here of a PC on which things are `larger` than here.
fn seen(name: &str, larger: f64, sizable: bool) -> (Seen, f64) {
    let seen = Seen::new(name);
    let dpi = (here() * larger).round() as u32;
    seen.shown.set_scale(scale(dpi, sizable, false));
    (seen, here() / f64::from(dpi))
}

/// The sizes that the other PC was told.
fn told(seen: &Seen) -> Vec<(u32, u32, bool)> {
    let events = seen.stage.events();
    let mut all = Vec::new();
    while let Ok(event) = events.try_recv() {
        let ShownEvent::Input(_, input) = event else {
            continue;
        };
        if let ShownInput::Size {
            width,
            height,
            whole,
        } = input
        {
            all.push((width, height, whole));
        }
    }
    all
}

/// Waits until it was told one, and nothing else after that.
#[track_caller]
fn wait_told(seen: &Seen, whole: bool) -> (u32, u32) {
    let (start, mut last) = (Instant::now(), None);
    let mut since = Instant::now();
    while last.is_none() || since.elapsed() < Duration::from_millis(80) {
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "it is told nothing"
        );
        if let Some(new) = told(seen).pop() {
            (last, since) = (Some(new), Instant::now());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let (w, h, now) = last.unwrap();
    assert_eq!(now, whole);
    (w, h)
}

#[track_caller]
fn wait_size(seen: &Seen, hwnd: HWND, wanted: (i32, i32)) {
    let start = Instant::now();
    while size(seen.picture(hwnd)) != wanted {
        let now = size(seen.picture(hwnd));
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{now:?}, not {wanted:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Things are as large in it as everywhere on this screen, and it shows all of them.
#[test]
#[ignore = "opens windows"]
fn a_window_is_as_large_as_things_are_here() {
    for (larger, sizable) in [
        (1.5, false),
        (1.5, true),
        (0.75, false),
        (0.75, true),
        (1.0, true),
    ] {
        let (seen, scale) = seen("Scaled", larger, sizable);
        let picture = fields(600, 420, 0);
        assert!(seen.shown.paint(&Patch::whole(&picture)));
        let hwnd = seen.wait();
        wait_size(&seen, hwnd, times((600, 420), scale));
        wait_fields(|| seen.picture(hwnd), &picture);
        // One of its own accord.
        let next = fields(500, 440, 9);
        assert!(seen.shown.paint(&Patch::whole(&next)));
        wait_size(&seen, hwnd, times((500, 440), scale));
        wait_fields(|| seen.picture(hwnd), &next);
        // Its screen has another scaling from now on.
        let dpi = here() as u32;
        seen.shown.set_scale(self::scale(dpi, sizable, false));
        wait_size(&seen, hwnd, (500, 440));
        wait_fields(|| seen.picture(hwnd), &next);
        assert_eq!(told(&seen), [], "it had room all the time");
    }
}

/// One that is larger than this screen gets the size that there is room for. If its
/// program refuses, all of it is to be seen all the same.
#[test]
#[ignore = "opens windows"]
fn one_that_is_too_large_gets_smaller() {
    let screen = size(work_area());
    for (larger, takes) in [(1.0, true), (1.4, true), (0.8, true), (1.4, false)] {
        let (seen, scale) = seen("Large", larger, true);
        let there = ((f64::from(screen.0) / scale) as u32 + 300, 500);
        assert!(
            seen.shown
                .paint(&Patch::whole(&fields(there.0, there.1, 0)))
        );
        let hwnd = seen.wait();
        let (w, h) = wait_told(&seen, false);
        assert!(times((w, h), scale).0 < screen.0, "{w}x{h}");
        assert_eq!(h, there.1, "it is only too wide");
        if takes {
            let next = fields(w, h, 9);
            assert!(seen.shown.paint(&Patch::whole(&next)));
            wait_size(&seen, hwnd, times((w, h), scale));
            wait_fields(|| seen.picture(hwnd), &next);
            std::thread::sleep(Duration::from_millis(1_100));
            assert_eq!(told(&seen), []);
        } else {
            let start = Instant::now();
            let shape = |at: (i32, i32)| f64::from(at.0) / f64::from(at.1);
            let wanted = f64::from(there.0) / f64::from(there.1);
            while (shape(size(seen.picture(hwnd))) - wanted).abs() > 0.02 {
                assert!(start.elapsed() < Duration::from_secs(3), "cut off");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let (at, room) = (area_of(hwnd), work_area());
        assert!(
            at.left >= room.left - 20 && at.right <= room.right + 20,
            "{at:?}"
        );
    }
}

/// Whoever drags an edge sees more or less of the program, not a larger or smaller
/// picture. Until the next one comes the old one stays in the corner as it is.
#[test]
#[ignore = "opens windows"]
fn an_edge_gives_it_another_size() {
    let (seen, scale) = seen("Edge", 1.25, true);
    let picture = fields(700, 500, 0);
    assert!(seen.shown.paint(&Patch::whole(&picture)));
    let hwnd = seen.wait();
    let before = times((700, 500), scale);
    wait_size(&seen, hwnd, before);
    wait_fields(|| seen.picture(hwnd), &picture);
    let whole = area_of(hwnd);
    let around = (size(whole).0 - before.0, size(whole).1 - before.1);
    // SAFETY: messages to our own window, whose pointer lives as long as each takes.
    let drag = |to: (i32, i32)| unsafe {
        let mut at = area_of(hwnd);
        (at.right, at.bottom) = (at.left + to.0, at.top + to.1);
        let edge = Some(WPARAM(WMSZ_RIGHT as usize));
        SendMessageW(hwnd, WM_SIZING, edge, Some(LPARAM(&raw mut at as isize)));
        let (w, h) = size(at);
        assert_eq!((w, h), to, "its shape is free");
        SetWindowPos(hwnd, Some(HWND_TOP), at.left, at.top, w, h, SWP_NOACTIVATE).unwrap();
    };
    // SAFETY: messages without pointers.
    let hand = |msg: u32| unsafe { SendMessageW(hwnd, msg, None, None) };
    hand(WM_ENTERSIZEMOVE);
    for step in 1..=12 {
        drag((size(whole).0 + 20 * step, size(whole).1 - 10 * step));
        assert_eq!(size(seen.picture(hwnd)), before);
        std::thread::sleep(Duration::from_millis(8));
    }
    let wanted = (before.0 + 240, before.1 - 120);
    let (w, h) = wait_told(&seen, false);
    let off = |a: (i32, i32), b: (i32, i32)| (a.0 - b.0).abs().max((a.1 - b.1).abs());
    assert!(off(times((w, h), scale), wanted) <= 1, "{w}x{h}");
    let next = fields(w, h, 5);
    assert!(seen.shown.paint(&Patch::whole(&next)));
    wait_size(&seen, hwnd, wanted);
    wait_fields(|| seen.picture(hwnd), &next);
    hand(WM_EXITSIZEMOVE);
    // Its program makes no smaller window: this one comes back to that.
    hand(WM_ENTERSIZEMOVE);
    drag((wanted.0 + around.0 - 200, wanted.1 + around.1 - 100));
    hand(WM_EXITSIZEMOVE);
    let small = wait_told(&seen, false);
    assert!(small.0 < w && small.1 < h);
    let start = Instant::now();
    let whole = (wanted.0 + around.0, wanted.1 + around.1);
    while off(size(area_of(hwnd)), whole) > 1 {
        let now = size(area_of(hwnd));
        assert!(start.elapsed() < Duration::from_secs(3), "{now:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    wait_size(&seen, hwnd, times((w, h), scale));
}

/// On the whole screen there is room for more, and afterwards for as much as before.
#[test]
#[ignore = "opens windows"]
fn on_the_whole_screen_it_gets_all_of_it() {
    let (seen, scale) = seen("Whole", 1.25, true);
    let picture = fields(700, 500, 0);
    assert!(seen.shown.paint(&Patch::whole(&picture)));
    let hwnd = seen.wait();
    wait_size(&seen, hwnd, times((700, 500), scale));
    // SAFETY: our own window.
    let _ = unsafe { ShowWindow(hwnd, SW_MAXIMIZE) };
    let (w, h) = wait_told(&seen, true);
    let mut room = RECT::default();
    // SAFETY: a live variable.
    unsafe { GetClientRect(hwnd, &mut room) }.unwrap();
    assert!((times((w, h), scale).0 - room.right).abs() <= 1, "{w}x{h}");
    let next = fields(w, h, 9);
    assert!(seen.shown.paint(&Patch::whole(&next)));
    wait_fields(|| seen.picture(hwnd), &next);
    assert_eq!(size(seen.picture(hwnd)).0, room.right);
    // SAFETY: as above.
    let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
    let (w, h) = wait_told(&seen, false);
    assert!(w.abs_diff(700) <= 1 && h.abs_diff(500) <= 1, "{w}x{h}");
    assert!(seen.shown.paint(&Patch::whole(&picture)));
    wait_size(&seen, hwnd, times((700, 500), scale));
    wait_fields(|| seen.picture(hwnd), &picture);
}

/// Its original is maximised by its own button, and later no longer: so is this one.
#[test]
#[ignore = "opens windows"]
fn it_is_maximised_when_its_original_is() {
    let (seen, larger) = seen("Follows", 1.25, true);
    let picture = fields(700, 500, 0);
    assert!(seen.shown.paint(&Patch::whole(&picture)));
    let hwnd = seen.wait();
    let before = area_of(hwnd);
    // SAFETY: a plain query.
    let zoomed = || unsafe { IsZoomed(hwnd) }.as_bool();
    let dpi = (here() * 1.25).round() as u32;
    seen.shown.set_scale(scale(dpi, true, true));
    soon("maximised", zoomed);
    let (w, h) = wait_told(&seen, true);
    let next = fields(w, h, 9);
    assert!(seen.shown.paint(&Patch::whole(&next)));
    wait_fields(|| seen.picture(hwnd), &next);
    std::thread::sleep(Duration::from_secs(1));
    seen.shown.set_scale(scale(dpi, true, false));
    soon("no longer", || !zoomed());
    wait_told(&seen, false);
    assert!(seen.shown.paint(&Patch::whole(&picture)));
    wait_size(&seen, hwnd, times((700, 500), larger));
    soon("where it was", || area_of(hwnd) == before);
    // One that cannot have another size stays as it is.
    std::thread::sleep(Duration::from_secs(1));
    seen.shown.set_scale(scale(dpi, false, true));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!zoomed());
}

fn frame_size(window: &Painted) -> (i32, i32) {
    size(frame(window.hwnd()).unwrap())
}

/// While it is away it takes the size that there is room for, but none that is larger than
/// its own screen. It comes back as it was, wherever that was.
#[test]
#[ignore = "opens windows"]
fn a_window_is_another_size_while_it_is_away() {
    let window = Painted::new(300, 200, 400, 300);
    window.show(50);
    // SAFETY: our own window.
    let zoom = |how| unsafe {
        let _ = ShowWindow(window.hwnd(), how);
    };
    let mut away = new();
    let screen = size(work_area());
    for how in [Return::OnTop, Return::Behind, Return::InFront] {
        for zoomed in [false, true] {
            zoom(if zoomed { SW_MAXIMIZE } else { SW_RESTORE });
            let before = area_of(window.hwnd());
            // Before it has left it is not known where it belongs.
            away.leave(id(&window), "OTHER");
            away.resize(id(&window), (520, 260), false);
            wait_arrived(1);
            soon("the first size", || frame_size(&window) == (520, 260));
            for n in 1..30 {
                away.resize(id(&window), (520 + n, 260 + n), n % 2 == 0);
            }
            soon("the last size", || frame_size(&window) == (549, 289));
            // SAFETY: a plain query.
            let is_zoomed = || unsafe { IsZoomed(window.hwnd()) }.as_bool();
            assert!(!is_zoomed());
            away.resize(id(&window), (700, 400), true);
            soon("maximised", || {
                is_zoomed() && frame_size(&window) == (700, 400)
            });
            away.resize(id(&window), (20_000, 15_000), true);
            soon("not more than all", || frame_size(&window) == screen);
            assert!(is_unseen(window.hwnd()));
            away.resize(id(&window), (300, 200), !zoomed);
            away.come_back(id(&window), how);
            soon("back", || widgets().is_empty());
            std::thread::sleep(Duration::from_millis(150));
            assert_eq!(area_of(window.hwnd()), before, "{how:?}, zoomed: {zoomed}");
            assert_eq!(is_zoomed(), zoomed);
        }
    }
}
