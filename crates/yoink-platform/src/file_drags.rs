//! Files that are dragged with the mouse from one PC to another (phase-5b
//! plan T2, ADR 0020).

use std::fmt;
use std::path::PathBuf;

use yoink_layout::PxPoint;

use crate::ClipboardFiles;

/// What became of a call to [`FileDrags`].
#[derive(Clone, PartialEq, Eq)]
pub enum DragEvent {
    /// The files and folders that were dragged when [`FileDrags::take`]
    /// ended it; none when it was something else.
    Taken(Vec<PathBuf>),
    /// The drag from [`FileDrags::carry`] with this number has begun. Yoink
    /// holds the left button down for it.
    Begun(u64),
}

impl fmt::Debug for DragEvent {
    /// File names are personal and never logged (invariant I6).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Taken(files) => write!(f, "Taken(<{} paths>)", files.len()),
            Self::Begun(number) => f.debug_tuple("Begun").field(number).finish(),
        }
    }
}

/// Takes files that are being dragged when the cursor leaves this PC, and
/// lets the drag go on where it arrives. No call waits for another program.
pub trait FileDrags: Send {
    /// Whether a program is dragging something right now, files or not.
    fn dragging(&self) -> bool;

    /// Sees to it that what is being dragged ends when the button is released
    /// at `at` next, and that no program gets it. [`DragEvent::Taken`]
    /// follows. `false` when that is not possible, so that the button must
    /// not be released.
    fn take(&self, at: PxPoint) -> bool;

    /// Lets a drag of `files` begin under the cursor, wherever that is, with a
    /// press of the left button. [`DragEvent::Begun`] follows; from then on it
    /// takes a release of that button to end it. Where that happens, a copy is
    /// dropped.
    fn carry(&self, number: u64, files: ClipboardFiles);

    /// The files of that drag are on this PC now. Programs that only take
    /// such ones can have them from here on.
    fn fetched(&self, number: u64, files: Vec<PathBuf>);

    /// Ends what is being carried here. From now on a release of the button
    /// drops nothing, and a drag that was only about to begin does not.
    fn cancel(&self);

    /// One queue for all of it: use a single consumer.
    fn events(&self) -> async_channel::Receiver<DragEvent>;
}
