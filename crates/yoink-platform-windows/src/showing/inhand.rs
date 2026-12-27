//! A window that shows one of another PC, in somebody's hand: it comes under the
//! cursor by its bar and follows it until the button is pressed there. From then on
//! Windows itself moves it, with all that belongs to that.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, VK_ESCAPE, VK_LBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, HTCAPTION, KillTimer, MSG, PM_REMOVE, PeekMessageW, PostMessageW,
    PostQuitMessage, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SendMessageW,
    SetTimer, SetWindowPos, ShowWindow, TranslateMessage, WM_KEYDOWN, WM_NCLBUTTONDOWN,
    WM_NCMOUSEMOVE, WM_QUIT,
};
use yoink_platform::{MouseButton, ShownEvent};

use super::hold;
use super::pane::{bar, dpi, fit, inside, outside, show, size_for, with, work_area};
use super::places::{height, scaled, width, within};
use super::stage::{Hold, lock};
use super::veil::ARRIVES_WITHIN;
use crate::input::is_down;

/// Something else may lie above all windows where the cursor is. After this time
/// the window just lies there.
const FOLLOWS_FOR: Duration = Duration::from_secs(1);
/// Shows a window again that has left in a hand, but is still from here.
pub const BACK: usize = 2;
const BACK_MS: u32 = 5_000;

/// What a window knows about the hand it is in.
#[derive(Debug, Clone, Copy)]
pub struct Hand {
    grip: u16,
    since: Instant,
    /// The button is down on it.
    pressed: bool,
}

/// Does what the mouse is to do with it.
pub fn on_holds(hwnd: HWND) {
    while let Some(Some(how)) = with(hwnd, |pane| lock(&pane.shared.holds).pop_front()) {
        match how {
            Hold::Take(size, grip) => {
                size_for(hwnd, size);
                let since = Instant::now();
                let pressed = false;
                let hand = Hand {
                    grip,
                    since,
                    pressed,
                };
                with(hwnd, |pane| pane.hand = Some(hand));
                follow(hwnd);
            }
            Hold::Put(size, grip, at) => put(hwnd, size, grip, at),
            Hold::Along => along(hwnd),
            Hold::Leave => leave(hwnd),
        }
    }
}

/// Where the upper left corner has to be for a cursor that is `at` to hold the bar at
/// this `grip`.
fn held(hwnd: HWND, grip: u16, at: POINT) -> POINT {
    let (all, room, bar) = (outside(hwnd), inside(hwnd), bar(hwnd));
    let edge = (width(&all) - width(&room)) / 2;
    let wanted = i64::from(width(&all)) * i64::from(grip) / 1_000;
    // Beside its buttons, not on them.
    let last = edge + bar.minimize.left - scaled(8, dpi(hwnd));
    let x = (wanted as i32).min(last).max(edge + 1);
    POINT {
        x: at.x - x,
        y: at.y - height(&bar.all) / 2,
    }
}

fn move_to(hwnd: HWND, at: POINT) {
    let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
    // SAFETY: a window of this thread.
    let _ = unsafe { SetWindowPos(hwnd, None, at.x, at.y, 0, 0, flags) };
}

/// It follows the cursor until the button is pressed on its bar. Then Windows moves it,
/// and this goes on for as long as that does. Now and then the press gets lost on its
/// way. Then it goes on following until the button is released.
fn follow(hwnd: HWND) {
    let hand = || with(hwnd, |pane| pane.hand).flatten();
    let step = |grip: u16| {
        if let Some(at) = hold::cursor() {
            move_to(hwnd, held(hwnd, grip, at));
        }
    };
    let Some(Hand { grip, since, .. }) = hand() else {
        return;
    };
    step(grip);
    show(hwnd);
    // The hand has gone on while the window came up.
    step(grip);
    let (mut msg, mut felt, mut lost) = (MSG::default(), false, false);
    let mut since_down = None::<Instant>;
    while hand().is_some_and(|hand| !hand.pressed) {
        // SAFETY: a live variable; the messages of this thread.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            // SAFETY: as above. The end is for the loop that all of them belong to.
            unsafe {
                if msg.message == WM_QUIT {
                    return PostQuitMessage(msg.wParam.0 as i32);
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // Windows does not look anew for each press what is under the cursor, so a
            // window that has only just come up may miss it. Once it feels the cursor,
            // it gets the press too.
            if !felt && msg.hwnd == hwnd && msg.message == WM_NCMOUSEMOVE {
                felt = true;
                with(hwnd, |pane| {
                    let there = ShownEvent::InHand(pane.shared.id);
                    let _ = pane.shared.events.try_send(there);
                });
            }
        }
        if !hand().is_some_and(|hand| !hand.pressed) {
            // Meanwhile Windows has moved it, or it was let go of.
            return;
        }
        let down = is_down(MouseButton::Left);
        let is_over = match since_down {
            // Nobody presses it.
            None => !down && since.elapsed() > FOLLOWS_FOR,
            Some(_) => !down,
        };
        if is_over {
            return let_go(hwnd);
        }
        // If it does arrive, Windows moves it from where it was then.
        let arrives =
            down && since_down.get_or_insert_with(Instant::now).elapsed() < ARRIVES_WITHIN;
        if !arrives {
            step(grip);
        }
        if down && !arrives && !lost {
            lost = true;
            tracing::info!("the press for a window in the hand got lost");
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The button has gone down on its bar.
pub fn pressed(hwnd: HWND) {
    with(hwnd, |pane| {
        if let Some(hand) = &mut pane.hand {
            hand.pressed = true;
        }
    });
}

/// It is not moved any more. One that came in a hand lies on the screen with all of
/// it.
pub fn let_go(hwnd: HWND) {
    if with(hwnd, |pane| pane.hand.take().is_some()) == Some(true) {
        fit(hwnd);
        hold::bring_in(hwnd);
    }
}

fn put(hwnd: HWND, size: (u32, u32), grip: u16, at: POINT) {
    // If the button is down on it already, its release ends that.
    let too_late = |hand: Option<Hand>| hand.is_some_and(|hand| hand.pressed);
    if with(hwnd, |pane| too_late(pane.hand)) == Some(true) {
        return;
    }
    size_for(hwnd, size);
    with(hwnd, |pane| pane.hand = None);
    let POINT { x, y } = held(hwnd, grip, at);
    let all = outside(hwnd);
    let mut place = RECT {
        left: x,
        top: y,
        right: x + width(&all),
        bottom: y + height(&all),
    };
    move_to(hwnd, POINT { x, y });
    within(&mut place, &work_area(hwnd, true));
    move_to(
        hwnd,
        POINT {
            x: place.left,
            y: place.top,
        },
    );
    show(hwnd);
}

/// The mouse has hold of the picture at a place that moves the original.
fn along(hwnd: HWND) {
    // SAFETY: plain window calls to a window of this thread. It is moved until the
    // button is released.
    unsafe {
        // The picture hears of that, and that the other PC can let go.
        let _ = ReleaseCapture();
        let Some(at) = hold::cursor().filter(|_| GetKeyState(VK_LBUTTON.0.into()) < 0) else {
            return;
        };
        let place = LPARAM((at.y as isize) << 16 | (at.x as isize & 0xFFFF));
        let part = WPARAM(HTCAPTION as usize);
        SendMessageW(hwnd, WM_NCLBUTTONDOWN, Some(part), Some(place));
    }
}

fn leave(hwnd: HWND) {
    with(hwnd, |pane| pane.hand = None);
    let escape = WPARAM(VK_ESCAPE.0.into());
    // SAFETY: plain window calls to a window of this thread. Escape ends the moving.
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
        let _ = PostMessageW(Some(hwnd), WM_KEYDOWN, escape, LPARAM(0x0001_0001));
        SetTimer(Some(hwnd), BACK, BACK_MS, None);
    }
}

/// It has left, and nobody has taken it.
pub fn back(hwnd: HWND) {
    // SAFETY: a window of this thread.
    unsafe {
        let _ = KillTimer(Some(hwnd), BACK);
        let _ = ShowWindow(hwnd, SW_SHOWNA);
    }
}
