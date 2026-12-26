//! Windows that can be shown on another PC (phase 6).

use std::sync::Arc;
use std::time::Duration;

use yoink_media::{Picture, Tile};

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

/// What the user does with a window that shows one of another PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShownEvent {
    /// The user has closed it.
    Closed(ShownId),
}

/// Where windows of other PCs are shown.
pub trait WindowStage: Send {
    /// Opens a window that shows `title` of the PC called `from`. `None` when
    /// that is not possible here.
    fn open(&mut self, id: ShownId, title: &str, from: &str) -> Option<Arc<dyn ShownWindow>>;

    /// What users do with these windows. Every call returns the same queue.
    fn events(&self) -> async_channel::Receiver<ShownEvent>;
}

/// A window here that shows one of another PC.
pub trait ShownWindow: Send + Sync {
    /// Shows `picture`. Only the parts in `changed` differ from the one before.
    fn paint(&self, picture: &Picture, changed: &[Tile]);

    /// The window calls itself something else now.
    fn set_title(&self, title: &str);

    /// Says how things are.
    fn set_state(&self, state: ShownState);

    /// Closes it. Whatever comes after that does nothing.
    fn close(&self);
}
