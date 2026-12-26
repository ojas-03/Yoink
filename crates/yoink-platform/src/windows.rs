//! Windows that can be shown on another PC (phase 6).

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
pub trait WindowCatalog: Send {
    /// All of them, the one used last first.
    fn list(&self) -> Vec<WindowInfo>;

    /// The one the user is working in, if it is one of them.
    fn in_front(&self) -> Option<WindowInfo>;
}
