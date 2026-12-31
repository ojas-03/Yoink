//! Windows that can be shown on another PC (phase 6), and leave their own for
//! that (phase 7).

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use yoink_layout::PxPoint;
use yoink_media::{FilmPart, Patch, Picture};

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

    /// How large things are in it, and whether its user could give it another size.
    /// `None` when it is gone.
    fn scale(&self, id: WindowId) -> Option<WindowScale>;

    /// Whether the mouse reaches this window at a place on the screen.
    fn mouse_reaches(&self, id: WindowId, at: PxPoint) -> bool;

    /// The same for the wheel. For that it matters what the screen shows: a window that
    /// the mouse has only just come to is not there yet.
    fn wheel_reaches(&self, id: WindowId, at: PxPoint) -> bool;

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

    /// The one that is being moved with the mouse right now, by its title bar.
    fn moved(&self) -> Option<InHand<WindowId>>;

    /// Ends that: the window is back where it was before. The button is still
    /// down, but no longer for this.
    fn stop_moving(&self);
}

/// A window that is held with the mouse at its upper edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InHand<T> {
    /// Which.
    pub window: T,
    /// Where along that edge, in thousandths of its width.
    pub grip: u16,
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

/// About the screen of a window, and what that means for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowScale {
    /// How large things are there: so many dots per inch, 96 for 100 %.
    pub dpi: u32,
    /// It can have another size.
    pub sizable: bool,
    /// It is maximised.
    pub whole: bool,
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

/// What somebody on another PC does with a window that is there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Used {
    /// Nothing.
    #[default]
    No,
    /// It has the keyboard. The mouse goes through it, as if it were not there.
    Keys,
    /// The mouse gets to it too.
    All,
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
    /// In the hand of whoever moves the cursor here, held at this
    /// [`grip`](InHand::grip). [`AwayEvent::InHand`] follows.
    InHand(u16),
}

/// What happens here with a window that is on another PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwayEvent {
    /// The user of this PC wants it back.
    Wanted(WindowId),
    /// It has come to the front here. The user may have chosen it in the taskbar,
    /// or its program did that by itself.
    InFront(WindowId),
    /// It is out of sight now, or it cannot be and stays.
    Left(WindowId),
    /// It is back and follows the cursor. Once the left button is pressed, Windows
    /// itself moves it with the mouse.
    InHand(WindowId),
    /// Whoever uses it from afar has begun to move it by its title bar.
    Moved(WindowId),
    /// He has minimised it. It goes on out of sight all the same, or there would be no
    /// picture of it.
    Minimized(WindowId),
    /// The user of this PC has put the widgets there.
    Placed(WidgetPlace),
}

/// Where the widgets lie: how far the first one is from the nearer side of its screen
/// and from its nearer end, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WidgetPlace {
    /// The nearer side is the right one.
    pub right: bool,
    /// How far it is from that.
    pub x: i32,
    /// The nearer end is the lower one.
    pub bottom: bool,
    /// How far it is from that.
    pub y: i32,
}

/// Windows of this PC that are on another one. They leave the screen here but go
/// on drawing, and a small widget with a picture of each stays (phase 7).
pub trait AwayWindows: Send {
    /// A window leaves for the PC called `to`. If it cannot leave the screen, it
    /// stays there as it is.
    fn leave(&mut self, id: WindowId, to: &str);

    /// Where the widgets go from now on. Until then that is the lower right corner.
    fn put_widgets(&mut self, at: WidgetPlace);

    /// Whether the PC that it is on can be reached.
    fn set_reachable(&mut self, id: WindowId, reachable: bool);

    /// Whoever uses it over there needs this of it, though it stays out of sight.
    /// When that is nothing any more, the keyboard goes back to where it was.
    fn set_used(&mut self, id: WindowId, how: Used);

    /// There is room for a picture of this size where it is now, so it gets that size,
    /// still out of sight and at most as large as its own screen. If that is the `whole`
    /// screen there, it is maximised. Its program may refuse. Once it is here again, it is
    /// as before.
    fn resize(&mut self, id: WindowId, size: (u32, u32), whole: bool);

    /// It is here again, as it was before.
    fn come_back(&mut self, id: WindowId, how: Return);

    /// Whether the cursor is on the title bar of one that has come back in a hand
    /// right now, so that nothing else would be pressed.
    fn is_at_hand(&self, id: WindowId) -> bool;

    /// The hand has let go of it before that: it stays where it is.
    fn let_go(&mut self, id: WindowId);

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

    /// The next picture comes at once, also if the window looks as it did. What was kept
    /// of the last one is not needed any more.
    fn again(&mut self);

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
    /// The cursor is beside the picture, with a button held that went down in it.
    /// This is the nearest place in it.
    Beside(PxPoint),
    /// There is room for a picture of this size: the program would do best to make its
    /// window as large, and to maximise it if this is the whole screen.
    Size {
        /// Pixels in a row.
        width: u32,
        /// Rows.
        height: u32,
        /// The window that shows it is maximised.
        whole: bool,
    },
}

impl fmt::Debug for ShownInput {
    /// Not even which key is said by [`InputEvent`].
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Event(event) => write!(f, "{event:?}"),
            Self::Focus => f.write_str("Focus"),
            Self::Release => f.write_str("Release"),
            Self::Restore => f.write_str("Restore"),
            Self::Beside(at) => write!(f, "Beside({at:?})"),
            Self::Size {
                width,
                height,
                whole,
            } => write!(f, "Size({width}x{height}, whole: {whole})"),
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
    /// It follows the cursor. Once the left button is pressed, Windows itself moves
    /// it with the mouse.
    InHand(ShownId),
}

/// Where windows of other PCs are shown.
pub trait WindowStage: Send {
    /// Opens a window that shows `title` of the PC called `from`. `None` when
    /// that is not possible here.
    fn open(&mut self, id: ShownId, title: &str, from: &str) -> Option<Arc<dyn ShownWindow>>;

    /// The one that is in front, if it is one of these.
    fn in_front(&self) -> Option<ShownId>;

    /// The one that is being moved with the mouse right now.
    fn moved(&self) -> Option<InHand<ShownId>>;

    /// Whether the cursor is on the bar of this one right now, so that nothing else
    /// would be pressed.
    fn is_at_hand(&self, id: ShownId) -> bool;

    /// The one whose picture is to be seen at this place of the screen, and which
    /// place in the picture that is.
    fn under(&self, at: PxPoint) -> Option<(ShownId, PxPoint)>;

    /// What is held in one of them goes on beside it, so the mouse is not its own any
    /// more. When this returns, that is so.
    fn let_go(&self);

    /// What users do with these windows. Every call returns the same queue.
    fn events(&self) -> async_channel::Receiver<ShownEvent>;
}

/// A window here that shows one of another PC.
pub trait ShownWindow: Send + Sync {
    /// Shows what is new of a picture. `false` when what was there before it is missing:
    /// then all of it is needed.
    fn paint(&self, patch: &Patch) -> bool;

    /// Whether this PC can show films. The first answer may take a moment.
    fn shows_films(&self) -> bool;

    /// Shows the next part of a film. `false` when that did not work: then the
    /// film has to begin anew. What [`Self::paint`] was given last still counts
    /// after a film.
    fn play(&self, part: &FilmPart) -> bool;

    /// How large the pictures are; `None` before the first one.
    fn size(&self) -> Option<(u32, u32)>;

    /// How large things are in the pictures, and whether [`ShownInput::Size`] has any
    /// effect. Without that they are shown as large as they are. When the original is
    /// maximised, or no longer, so is this one.
    fn set_scale(&self, scale: WindowScale);

    /// The window calls itself something else now.
    fn set_title(&self, title: &str);

    /// Says how things are.
    fn set_state(&self, state: ShownState);

    /// Says whether it can be used.
    fn set_access(&self, access: ShownAccess);

    /// How the cursor is to look over the picture.
    fn set_cursor(&self, shape: CursorShape);

    /// Puts it into the hand of whoever moves the cursor here, held at this `grip`
    /// (see [`InHand`]), also if there is no picture yet: those will be as large as
    /// `size`. [`ShownEvent::InHand`] follows. Once it is let go of, all of it comes
    /// onto the screen.
    fn take_in_hand(&self, size: (u32, u32), grip: u16);

    /// It was let go of at this place before it was in the hand: it lies there.
    fn put_down(&self, size: (u32, u32), grip: u16, at: PxPoint);

    /// The user holds it at a place that moves windows, though this is only a
    /// picture of one here. From now on it moves with the mouse.
    fn move_along(&self);

    /// It is on its way to another PC in somebody's hand, and no longer to be seen
    /// here. The button is still down, but no longer for this.
    fn leave_hand(&self);

    /// The user has minimised the window, so its picture goes to the taskbar here.
    fn minimize(&self);

    /// Closes it. Whatever comes after that does nothing.
    fn close(&self);
}
