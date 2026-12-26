//! Looking at files that another program has named (phase-5b plan T2).

/// The rights for files that another program has named, on the clipboard or
/// by dragging them. Yoink may run as administrator. That program does not,
/// and must not get protected files sent to another PC this way.
pub trait UserRights: Send + Sync {
    /// Runs `work` on this thread with the rights that the user has in File
    /// Explorer, or not at all when they cannot be had.
    fn run(&self, work: &mut dyn FnMut());
}

impl dyn UserRights + '_ {
    /// What `work` returns, done with those rights; `None` when they cannot
    /// be had.
    pub fn with<T>(&self, work: impl FnOnce() -> T) -> Option<T> {
        let (mut work, mut result) = (Some(work), None);
        self.run(&mut || result = work.take().map(|work| work()));
        result
    }
}

/// The rights that this process has anyway.
#[derive(Debug, Clone, Copy, Default)]
pub struct OwnRights;

impl UserRights for OwnRights {
    fn run(&self, work: &mut dyn FnMut()) {
        work();
    }
}
