//! Whether Windows starts Yoink.

/// Whether this Yoink starts when its user signs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartState {
    /// It does.
    On,
    /// It does not.
    #[default]
    Off,
    /// It cannot from the folder where it is. Any program could put itself in its place
    /// there, and would be started with more rights than it has.
    NotFromHere,
    /// It has the rights of somebody else than the user who has signed in, so Windows
    /// could not give it those without a question.
    NotForThisUser,
}

/// Lets Windows start Yoink when its user signs in. Windows is asked anew each time, as he
/// can change that there too. Every call may take a while.
pub trait Autostart: Send + Sync {
    /// How it is now.
    fn state(&self) -> StartState;

    /// Changes it. `Err` says what Windows did not like, for the log.
    fn set(&self, on: bool) -> Result<(), String>;
}
