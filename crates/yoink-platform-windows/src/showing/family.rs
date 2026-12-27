//! Menus, lists and dialogs in the picture of their window.
//!
//! Each of them is a window of its own. Windows can take them into the picture
//! by itself, but only the newest version, and all of it turns black once the
//! window is out of sight on its PC. So they are found here, each gets a thread
//! that takes pictures of it, and those are laid into the picture of the window.

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, TRUE};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GA_ROOTOWNER, GUITHREADINFO, GWL_EXSTYLE, GWL_STYLE, GetAncestor,
    GetGUIThreadInfo, GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowThreadProcessId,
    IsWindowVisible, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, WINDOW_EX_STYLE, WINDOW_STYLE,
    WS_CAPTION, WS_EX_LAYERED,
};
use windows::core::BOOL;
use yoink_media::Picture;
use yoink_platform::{FilmLook, Look, PATIENCE, WindowGone, WindowView};

use super::asked::Asked;
use super::card::Card;
use super::stage::lock;
use super::unseen::is_unseen;
use super::{frame, is_minimized, source};

/// How often new ones are looked for, and how often once there are some. A look
/// takes a twentieth of a millisecond.
const LOOK: Duration = Duration::from_millis(40);
const LOOK_OFTEN: Duration = Duration::from_millis(8);
/// A window that its program has hidden for so long is as good as closed. Some
/// hide it for a moment when they fill the screen.
const HIDDEN: Duration = Duration::from_secs(1);
/// So long they paint themselves when asked, which works at once but costs their
/// program time. Windows' own capture needs a moment to begin, and by then most
/// menus are gone.
const YOUNG: Duration = Duration::from_millis(500);

/// One of the two ways to get pictures of a single window.
pub trait Source: WindowView {
    /// Like [`WindowView::next`], but with this much patience.
    fn next_within(
        &mut self,
        picture: &mut Picture,
        patience: Duration,
    ) -> Result<Look, WindowGone>;

    /// The next picture is given in any case, even if nothing has changed.
    fn again(&mut self);

    /// The graphics card that it works with.
    fn card(&self) -> Option<Card>;

    /// Windows draws a border around the window, to say that it is being captured.
    fn has_border(&self) -> bool;
}

/// What decides whether a window belongs to another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Kin {
    /// That one owns it, or owns the one that does.
    owned: bool,
    /// Nobody owns it, as with many menus and lists.
    free: bool,
    /// The same thread made both.
    same_maker: bool,
    /// It has a bar with a name, so it stands for itself.
    named: bool,
    /// The program is at work in the other one, or has a menu of it open.
    at_work: bool,
}

impl Kin {
    fn belongs(self) -> bool {
        self.owned || self.free && self.same_maker && !self.named && self.at_work
    }

    fn may_belong(self) -> bool {
        Self {
            at_work: true,
            ..self
        }
        .belongs()
    }
}

/// The window that owns this one in the end, or itself.
pub fn owner(hwnd: HWND) -> HWND {
    // SAFETY: a plain query.
    unsafe { GetAncestor(hwnd, GA_ROOTOWNER) }
}

/// The thread that made a window.
pub fn maker(hwnd: HWND) -> u32 {
    // SAFETY: a plain query; 0 for a window that is gone.
    unsafe { GetWindowThreadProcessId(hwnd, None) }
}

/// Whether the program of `hwnd` is at work in it: it has the keyboard there, or
/// a menu is open.
fn is_at_work(hwnd: HWND) -> bool {
    let mut about = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a live variable that says its size.
    let known = unsafe { GetGUIThreadInfo(maker(hwnd), &mut about) }.is_ok();
    let within = |other: HWND| !other.is_invalid() && owner(other) == hwnd;
    known && (within(about.hwndMenuOwner) || within(about.hwndActive))
}

/// Whether `other` is a menu, a list or a dialog of `hwnd`, whether or not it is
/// to be seen yet.
pub fn belongs(other: HWND, hwnd: HWND) -> bool {
    kinship(other, hwnd).is_some_and(|kin| kin.belongs() || kin.may_belong() && is_at_work(hwnd))
}

/// The same for one that was only just made. For some it is not known yet: a menu
/// is there before Windows says which window it is for.
pub fn may_belong(other: HWND, hwnd: HWND) -> bool {
    kinship(other, hwnd).is_some_and(Kin::may_belong)
}

/// All but whether the program is at work in `hwnd`: that is only asked for the
/// few that it depends on.
fn kinship(other: HWND, hwnd: HWND) -> Option<Kin> {
    if other == hwnd || other.is_invalid() {
        return None;
    }
    let root = owner(other);
    // SAFETY: a plain query.
    let style = WINDOW_STYLE(unsafe { GetWindowLongPtrW(other, GWL_STYLE) } as u32);
    Some(Kin {
        owned: root == hwnd,
        free: root == other,
        same_maker: maker(other) == maker(hwnd) && maker(hwnd) != 0,
        named: style.contains(WS_CAPTION),
        at_work: false,
    })
}

/// Whether anything of a window is on the screen, or would be if it were not out
/// of sight because of us.
fn is_shown(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: plain queries into live variables; without an answer they stay.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || is_minimized(hwnd) {
            return false;
        }
        let size = size_of_val(&cloaked) as u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size);
        let style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let nothing = style.contains(WS_EX_LAYERED) && opacity(hwnd) == Some(0);
        cloaked == 0 && (!nothing || is_unseen(hwnd))
    }
}

/// How much of a window is to be seen, of 255, if it says so itself.
fn opacity(hwnd: HWND) -> Option<u8> {
    let (mut key, mut alpha) = (COLORREF(0), 255u8);
    let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
    let (to_key, to_alpha, to_flags) = (&raw mut key, &raw mut alpha, &raw mut flags);
    // SAFETY: live variables.
    unsafe { GetLayeredWindowAttributes(hwnd, Some(to_key), Some(to_alpha), Some(to_flags)) }
        .ok()?;
    flags.contains(LWA_ALPHA).then_some(alpha)
}

/// All windows of this desktop, from the front to the back.
pub fn all_windows() -> Vec<HWND> {
    unsafe extern "system" fn add(hwnd: HWND, all: LPARAM) -> BOOL {
        // SAFETY: the list below, which waits for us.
        unsafe { (*(all.0 as *mut Vec<HWND>)).push(hwnd) };
        TRUE
    }
    let mut all: Vec<HWND> = Vec::new();
    // SAFETY: `add` only uses the pointer as the list it is, and only until this
    // returns.
    let _ = unsafe { EnumWindows(Some(add), LPARAM(&raw mut all as isize)) };
    all
}

/// The menus, lists and dialogs of `hwnd` that are open, from the back to the
/// front.
pub fn family(hwnd: HWND) -> Vec<HWND> {
    let mut all = all_windows();
    all.retain(|other| is_shown(*other) && belongs(*other, hwnd));
    all.reverse();
    all
}

/// How one of them looks.
#[derive(Default)]
struct Seen {
    picture: Option<Picture>,
    /// Grows with every change.
    number: u64,
}

/// One of them, with a thread that takes its pictures. That ends with this.
struct Member {
    hwnd: isize,
    seen: Arc<Mutex<Seen>>,
}

impl Member {
    fn new(hwnd: HWND, card: Option<Card>) -> Self {
        let seen = Arc::<Mutex<Seen>>::default();
        let (theirs, hwnd) = (Arc::downgrade(&seen), hwnd.0 as isize);
        let thread = std::thread::Builder::new().name("yoink-member".into());
        if let Err(error) = thread.spawn(move || watch(hwnd, card, &theirs)) {
            tracing::warn!(%error, "a menu or a dialog is not in the picture");
        }
        Self { hwnd, seen }
    }
}

/// Takes pictures of a menu or a dialog, until nobody wants them any more.
fn watch(hwnd: isize, card: Option<Card>, seen: &Weak<Mutex<Seen>>) -> Option<()> {
    let hwnd = HWND(hwnd as _);
    let mut picture = Picture::new(1, 1)?;
    let mut look = |from: &mut dyn Source| {
        let look = from.next(&mut picture).ok()?;
        let seen = seen.upgrade()?;
        if look == Look::New {
            let mut seen = lock(&seen);
            seen.picture = Some(picture.clone());
            seen.number += 1;
        }
        Some(())
    };
    let (begun, mut asked) = (Instant::now(), Asked::new(hwnd).ok()?);
    while begun.elapsed() < YOUNG {
        look(&mut asked)?;
    }
    let mut source = source(hwnd, card).ok()?;
    loop {
        look(&mut *source)?;
    }
}

/// Lays a picture into another one, with its upper left corner at `x` and `y`.
/// What does not fit is left out.
fn lay(under: &mut Picture, over: &Picture, (x, y): (i32, i32)) {
    let wide = under.width() as i32;
    let (from, to) = (x.max(0), (x + over.width() as i32).min(wide));
    if from >= to {
        return;
    }
    let len = (to - from) as usize * 4;
    let row = over.width() as usize * 4;
    let skipped = (from - x) as usize * 4;
    let below = wide as usize * 4;
    let rows = under.bytes_mut().chunks_exact_mut(below);
    let over = over.bytes().chunks_exact(row);
    // Either of the two may begin above the other.
    let rows = rows.skip(y.max(0) as usize);
    let over = over.skip((-y).max(0) as usize);
    for (row, over) in rows.zip(over) {
        let row = &mut row[from as usize * 4..][..len];
        let over = &over[skipped..][..len];
        let pixels = over.as_chunks::<4>().0;
        for (to, from) in row.as_chunks_mut::<4>().0.iter_mut().zip(pixels) {
            blend(to, *from);
        }
    }
}

/// Lays a pixel over another one. Its colours are multiplied with its opacity
/// already, which some programs leave at 0 though they have painted.
fn blend(to: &mut [u8; 4], from: [u8; 4]) {
    match from {
        [0, 0, 0, 0] => {}
        [.., 0 | 255] => *to = from,
        [.., alpha] => {
            let rest = 255 - u32::from(alpha);
            for (to, from) in to.iter_mut().zip(from) {
                let below = (u32::from(*to) * rest + 127) / 255;
                *to = (u32::from(from) + below).min(255) as u8;
            }
        }
    }
}

/// What lies in a picture: which window, how it looked, and where.
type Laid = (isize, u64, (i32, i32));

/// The pictures of a window, with all that belongs to it.
pub struct Whole {
    /// As an integer: `HWND` is not `Send`.
    hwnd: isize,
    source: Box<dyn Source>,
    members: Vec<Member>,
    /// How the window itself looks, while there is something to lay into it.
    base: Picture,
    laid: Vec<Laid>,
    /// Since when its program has hidden it.
    hidden: Option<Instant>,
}

impl Whole {
    pub fn new(hwnd: HWND, source: Box<dyn Source>) -> Result<Self, WindowGone> {
        Ok(Self {
            hwnd: hwnd.0 as isize,
            source,
            members: Vec::new(),
            base: Picture::new(1, 1).ok_or(WindowGone::Refused)?,
            laid: Vec::new(),
            hidden: None,
        })
    }

    /// Looks what belongs to it now.
    fn look(&mut self) -> Result<(), WindowGone> {
        let hwnd = HWND(self.hwnd as _);
        // SAFETY: a plain query.
        if unsafe { IsWindowVisible(hwnd) }.as_bool() {
            self.hidden = None;
        } else if self.hidden.get_or_insert_with(Instant::now).elapsed() > HIDDEN {
            return Err(WindowGone::Closed);
        }
        if self.source.has_border() && is_unseen(hwnd) {
            // Of a window that is out of sight that would be all there is to see.
            self.source = Box::new(Asked::new(hwnd)?);
        }
        let mut before = std::mem::take(&mut self.members);
        let had = !before.is_empty();
        for hwnd in family(hwnd) {
            let known = before.iter().position(|m| m.hwnd == hwnd.0 as isize);
            let member = match known {
                Some(at) => before.swap_remove(at),
                None => Member::new(hwnd, self.source.card()),
            };
            self.members.push(member);
        }
        if had == self.members.is_empty() {
            // From now on there is something in the picture, or nothing any more.
            self.source.again();
            self.laid.clear();
        }
        Ok(())
    }

    /// What would lie in the picture now.
    fn to_lay(&self) -> Vec<Laid> {
        let Some(window) = frame(HWND(self.hwnd as _)) else {
            return Vec::new();
        };
        let place = |member: &Member| {
            let number = lock(&member.seen).number;
            let at = frame(HWND(member.hwnd as _)).filter(|_| number > 0)?;
            Some((
                member.hwnd,
                number,
                (at.left - window.left, at.top - window.top),
            ))
        };
        self.members.iter().filter_map(place).collect()
    }

    /// Like [`WindowView::next`], for a moment only.
    fn next_now(&mut self, picture: &mut Picture, left: Duration) -> Result<Look, WindowGone> {
        if self.members.is_empty() {
            return self.source.next_within(picture, left.min(LOOK));
        }
        let look = self
            .source
            .next_within(&mut self.base, left.min(LOOK_OFTEN))?;
        let now = self.to_lay();
        if look != Look::New && now == self.laid {
            return Ok(look);
        }
        picture.clone_from(&self.base);
        for (hwnd, _, at) in &now {
            let member = self.members.iter().find(|m| m.hwnd == *hwnd);
            if let Some(over) = member.and_then(|m| lock(&m.seen).picture.clone()) {
                lay(picture, &over, *at);
            }
        }
        self.laid = now;
        Ok(Look::New)
    }
}

impl WindowView for Whole {
    fn next(&mut self, picture: &mut Picture) -> Result<Look, WindowGone> {
        let end = Instant::now() + PATIENCE;
        loop {
            self.look()?;
            let left = end.saturating_duration_since(Instant::now());
            let look = self.next_now(picture, left)?;
            // One that is minimised only for a moment is not worth a word.
            if look == Look::New || left.is_zero() {
                return Ok(look);
            }
        }
    }

    fn can_film(&mut self) -> bool {
        self.members.is_empty() && self.source.can_film()
    }

    fn next_as_film(&mut self, anew: bool) -> Result<FilmLook, WindowGone> {
        self.look()?;
        if !self.members.is_empty() {
            // They are only in exact pictures.
            return Ok(FilmLook::No);
        }
        self.source.next_as_film(anew)
    }

    fn title(&self) -> String {
        self.source.title()
    }
}

impl std::fmt::Debug for Whole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Whole").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    const MENU: Kin = Kin {
        owned: false,
        free: true,
        same_maker: true,
        named: false,
        at_work: true,
    };

    #[test]
    fn a_window_knows_its_own() {
        assert!(MENU.belongs());
        let owned = Kin {
            owned: true,
            free: false,
            same_maker: false,
            named: true,
            at_work: false,
        };
        assert!(owned.belongs(), "a dialog, even of another program");
        let others = [
            // A menu of another window of the same program.
            Kin {
                at_work: false,
                ..MENU
            },
            Kin {
                free: false,
                ..MENU
            },
            // The other window itself.
            Kin {
                named: true,
                ..MENU
            },
            Kin {
                same_maker: false,
                ..MENU
            },
        ];
        for other in others {
            assert!(!other.belongs(), "{other:?}");
        }
    }

    fn filled(width: u32, height: u32, pixel: [u8; 4]) -> Picture {
        let mut picture = Picture::new(width, height).unwrap();
        picture.bytes_mut().as_chunks_mut().0.fill(pixel);
        picture
    }

    fn pixel(picture: &Picture, x: u32, y: u32) -> [u8; 3] {
        let at = ((y * picture.width() + x) * 4) as usize;
        picture.bytes()[at..at + 3].try_into().unwrap()
    }

    #[test]
    fn a_menu_is_laid_where_it_is() {
        let menu = filled(4, 3, [9, 9, 9, 255]);
        for (x, y) in [
            (2, 1),
            (-2, -1),
            (8, 6),
            (0, 0),
            (-4, 0),
            (10, 0),
            (0, -3),
            (0, 8),
        ] {
            let mut picture = filled(10, 8, [1, 1, 1, 0]);
            lay(&mut picture, &menu, (x, y));
            for (px, py) in (0..10).flat_map(|px| (0..8).map(move |py| (px, py))) {
                let inside = (x..x + 4).contains(&px) && (y..y + 3).contains(&py);
                let wanted = if inside { [9; 3] } else { [1; 3] };
                assert_eq!(pixel(&picture, px as u32, py as u32), wanted, "{x},{y}");
            }
        }
    }

    /// Larger than the window on every side.
    #[test]
    fn a_dialog_may_be_larger_than_its_window() {
        let mut picture = filled(5, 4, [1, 1, 1, 255]);
        lay(&mut picture, &filled(20, 20, [7, 7, 7, 255]), (-6, -7));
        assert_eq!(picture, filled(5, 4, [7, 7, 7, 255]));
    }

    #[test]
    fn soft_corners_let_the_window_through() {
        let mut picture = filled(1, 1, [100, 200, 50, 255]);
        lay(&mut picture, &filled(1, 1, [0, 0, 0, 0]), (0, 0));
        assert_eq!(pixel(&picture, 0, 0), [100, 200, 50]);
        // Half of white over it.
        lay(&mut picture, &filled(1, 1, [128, 128, 128, 128]), (0, 0));
        assert_eq!(pixel(&picture, 0, 0), [178, 228, 153]);
        // Painted without a word about how much is to be seen.
        lay(&mut picture, &filled(1, 1, [10, 20, 30, 0]), (0, 0));
        assert_eq!(pixel(&picture, 0, 0), [10, 20, 30]);
    }
}
