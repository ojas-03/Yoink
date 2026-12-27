//! Windows that can be shown on another PC (phase 6), and leave their own for
//! that (phase 7).

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use yoink_layout::{PxPoint, Side};
use yoink_media::{FilmPart, Picture, Tile};

use crate::input::InputEvent;

/// Names a window of this PC for as long as it is open. It never leaves this
/// PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId(pub u64);

/// A window that can be shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    /// Its name for this PC.
    pub id: WindowId,
    /// What it calls itself. Any program can write anything here.
    pub title: String,
    /// There is no picture of it while it is minimised.
    pub minimized: bool,
}

/// Which windows of this PC can be shown on another one.
pub trait WindowCatalog: Send + Sync {
    /// All of them, the one used last first.
    fn list(&self) -> Vec<WindowInfo>;

    /// One of them; `None` when it is not there any more.
    fn info(&self, id: WindowId) -> Option<WindowInfo>;

    /// The one the user is working in, if it is one of them.
    fn in_front(&self) -> Option<WindowInfo>;

    /// Begins to take pictures of one. That may take a second.
    fn view(&self, id: WindowId) -> Result<Box<dyn WindowView>, WindowGone>;

    /// Where it is on the screen; `None` while it is minimised or when it is
    /// gone.
    fn frame(&self, id: WindowId) -> Option<WindowFrame>;

    /// Whether the mouse reaches this window at a place on the screen.
    fn mouse_reaches(&self, id: WindowId, at: PxPoint) -> bool;

    /// Whether keys go to this window.
    fn keys_reach(&self, id: WindowId) -> bool;

    /// What whoever only sees its picture misses now.
    fn hitch(&self, id: WindowId) -> Option<Hitch>;

    /// Brings it to the front, also from the taskbar, and the keyboard to it. If
    /// it is to be clicked at a place beyond the screen, it comes in as well.
    /// Does not wait until it is there.
    fn bring_to_front(&self, id: WindowId, click: Option<PxPoint>);

    /// How the cursor looks now, wherever it is. `None` while a program hides
    /// it, as many do while the user types.
    fn cursor(&self) -> Option<CursorShape>;
}

/// Why the picture of a window is not all there is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hitch {
    /// A dialog of it waits for an answer, and is not in the picture or not all
    /// of it.
    Dialog,
    /// Other windows lie on all of it, and its program is one that stops drawing
    /// then. The picture stands still.
    Covered,
}

/// Where a window of this PC is on the screen. Its picture is as large.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowFrame {
    /// The upper left corner.
    pub corner: PxPoint,
    /// Pixels in a row.
    pub width: i32,
    /// Rows.
    pub height: i32,
}

/// Why a window cannot be shown (any more).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WindowGone {
    /// It was closed, or it never was there.
    #[error("the window is closed")]
    Closed,
    /// Windows gives no pictures of it.
    #[error("Windows gives no pictures of it")]
    Refused,
}

/// How a window that was on another PC comes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Return {
    /// The user of this PC goes on with it here: to the front, and the keyboard
    /// to it.
    InFront,
    /// On top of the others, while the keyboard stays where it is.
    OnTop,
    /// Behind the one that is in use here.
    Behind,
}

/// What happens here with a window that is on another PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwayEvent {
    /// The user of this PC wants it back.
    Wanted(WindowId),
    /// It has come to the front here. The user may have chosen it in the taskbar,
    /// or its program did that by itself.
    InFront(WindowId),
}

/// Windows of this PC that are on another one. They leave the screen here but go
/// on drawing, and a small widget with a picture of each stays (phase 7).
pub trait AwayWindows: Send {
    /// A window leaves for the PC called `to`, which lies on this `side`. If it
    /// cannot leave the screen, it stays there as it is.
    fn leave(&mut self, id: WindowId, to: &str, side: Side);

    /// Whether the PC that it is on can be reached.
    fn set_reachable(&mut self, id: WindowId, reachable: bool);

    /// While it is `used` over there, the mouse gets to it, though it stays out
    /// of sight. Afterwards the keyboard goes back to where it was.
    fn set_used(&mut self, id: WindowId, used: bool);

    /// It is here again, as it was before.
    fn come_back(&mut self, id: WindowId, how: Return);

    /// What happens with them. Every call returns the same queue.
    fn events(&self) -> async_channel::Receiver<AwayEvent>;
}

/// What a window looks like, as a film.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilmLook {
    /// It has changed, and this is how it looks now.
    Part(FilmPart),
    /// It has not changed for a while.
    Same,
    /// It is minimised, so there is no picture of it.
    Minimized,
    /// This PC cannot make a film of it now.
    No,
}

/// What there is to say about a window that is being shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    /// It has changed, and this is how it looks now.
    New,
    /// It has not changed for a while.
    Same,
    /// It is minimised, so there is no picture of it.
    Minimized,
}

/// How long [`WindowView::next`] may take when nothing changes.
pub const PATIENCE: Duration = Duration::from_millis(200);

/// Pictures of one window, as it changes.
pub trait WindowView: Send {
    /// Waits until the window looks different from the last time and paints
    /// that into `picture`, whose size may change with it. What it looked like
    /// in between is left out. Answers at the latest after [`PATIENCE`].
    fn next(&mut self, picture: &mut Picture) -> Result<Look, WindowGone>;

    /// Whether this PC can make a film of it now. The first question may begin
    /// with preparations that take a moment: ask again. Never waits for them.
    fn can_film(&mut self) -> bool;

    /// Like [`Self::next`], but gives the next part of a film: far smaller when
    /// much changes, though not exact. The two do not know what the other has
    /// given. With `anew` the film begins with this part.
    fn next_as_film(&mut self, anew: bool) -> Result<FilmLook, WindowGone>;

    /// What it calls itself now.
    fn title(&self) -> String;
}

/// Names a window here that shows one of another PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShownId(pub u64);

/// What a window that shows one of another PC has to say to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShownState {
    /// It shows what the other PC sends.
    Live,
    /// The window is minimised over there, so nothing new comes.
    Minimized,
    /// The other PC is out of reach. It may come back.
    Away,
}

/// What the user does with the mouse and the keyboard inside a window that shows
/// one of another PC. Places are in pixels of its picture.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ShownInput {
    /// The mouse or the keyboard, as everywhere else. The wheel turns where the
    /// cursor was last. There is no [`InputEvent::MouseDelta`].
    Event(InputEvent),
    /// The window has got the focus.
    Focus,
    /// It has lost the focus: nothing is held any more.
    Release,
    /// It is minimised over there, and the user wants to have it back.
    Restore,
}

impl fmt::Debug for ShownInput {
    /// Not even which key is said by [`InputEvent`].
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Event(event) => write!(f, "{event:?}"),
            Self::Focus => f.write_str("Focus"),
            Self::Release => f.write_str("Release"),
            Self::Restore => f.write_str("Restore"),
        }
    }
}

/// Whether a window that shows one of another PC can be used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ShownAccess {
    /// It can.
    #[default]
    Free,
    /// Somebody is using its PC just now.
    InUse,
    /// The user of its PC does not allow that.
    WatchOnly,
    /// Something else lies on that part of it there.
    Covered,
    /// The screen of its PC is locked. The picture stands still.
    Locked,
    /// A dialog of it is open there that is not to be seen here.
    Dialog,
}

/// How a cursor looks: one of Windows' own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[expect(missing_docs, reason = "the names of Windows' own cursors")]
pub enum CursorShape {
    #[default]
    Arrow,
    Text,
    Hand,
    Wait,
    ArrowWait,
    Cross,
    SizeWe,
    SizeNs,
    SizeNwse,
    SizeNesw,
    SizeAll,
    No,
    Help,
}

/// What the user does with a window that shows one of another PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShownEvent {
    /// The user has closed it.
    Closed(ShownId),
    /// The user does something in it.
    Input(ShownId, ShownInput),
}

/// Where windows of other PCs are shown.
pub trait WindowStage: Send {
    /// Opens a window that shows `title` of the PC called `from`. `None` when
    /// that is not possible here.
    fn open(&mut self, id: ShownId, title: &str, from: &str) -> Option<Arc<dyn ShownWindow>>;

    /// The one that is in front, if it is one of these.
    fn in_front(&self) -> Option<ShownId>;

    /// What users do with these windows. Every call returns the same queue.
    fn events(&self) -> async_channel::Receiver<ShownEvent>;
}

/// A window here that shows one of another PC.
pub trait ShownWindow: Send + Sync {
    /// Shows `picture`. Only the parts in `changed` differ from the one before.
    fn paint(&self, picture: &Picture, changed: &[Tile]);

    /// Whether this PC can show films. The first answer may take a moment.
    fn shows_films(&self) -> bool;

    /// Shows the next part of a film. `false` when that did not work: then the
    /// film has to begin anew. What [`Self::paint`] was given last still counts
    /// after a film.
    fn play(&self, part: &FilmPart) -> bool;

    /// The window calls itself something else now.
    fn set_title(&self, title: &str);

    /// Says how things are.
    fn set_state(&self, state: ShownState);

    /// Says whether it can be used.
    fn set_access(&self, access: ShownAccess);

    /// How the cursor is to look over the picture.
    fn set_cursor(&self, shape: CursorShape);

    /// Closes it. Whatever comes after that does nothing.
    fn close(&self);
}
