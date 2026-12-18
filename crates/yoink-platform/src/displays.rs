//! Monitor enumeration and change notification (spec 3.4). The engine
//! re-enumerates on every event, so events carry no payload: they only say
//! "the monitor set changed". The Win32 implementation lives in
//! `yoink-platform-windows`, a fake for tests in `yoink-testkit`.

/// Why [`Displays::enumerate`] failed. The message names the OS call and
/// its error code, never monitor contents.
#[derive(Debug, thiserror::Error)]
pub enum DisplaysError {
    /// A Windows display call failed.
    #[error("display enumeration failed: {0}")]
    Os(String),
}

/// Why [`DisplaysEvents::try_recv`] returned nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TryRecvDisplaysError {
    /// No change notification is queued right now.
    #[error("no display change is queued")]
    Empty,
    /// The watcher has stopped and every queued event has been read.
    #[error("the display watcher has stopped")]
    Closed,
}

/// Why [`DisplaysEvents::recv`] returned nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecvDisplaysError {
    /// The watcher has stopped and every queued event has been read.
    #[error("the display watcher has stopped")]
    Closed,
}

/// Debounced "the monitor set changed" notifications (spec 3.4);
/// re-enumerate on each one.
///
/// Like `EventReceiver` in `yoink-core`, clones share one queue, so
/// events are split between clones rather than broadcast: use a single
/// consumer. The engine calls [`Displays::events`] exactly once.
#[derive(Clone)]
pub struct DisplaysEvents {
    /// The watcher's event queue.
    inner: async_channel::Receiver<()>,
}

impl DisplaysEvents {
    /// Wraps the receiving end of a display-watch channel. Called by
    /// `Displays` implementations, which live in other crates
    /// (`yoink-platform-windows`, `yoink-testkit`).
    pub fn new(inner: async_channel::Receiver<()>) -> Self {
        Self { inner }
    }

    /// Returns `Ok(())` if a change notification is already queued.
    /// Never blocks.
    pub fn try_recv(&self) -> Result<(), TryRecvDisplaysError> {
        self.inner.try_recv().map_err(|e| match e {
            async_channel::TryRecvError::Empty => TryRecvDisplaysError::Empty,
            async_channel::TryRecvError::Closed => TryRecvDisplaysError::Closed,
        })
    }

    /// Waits for a change notification or for the watcher to stop.
    /// Works on any async executor (GPUI's or Tokio's).
    pub async fn recv(&self) -> Result<(), RecvDisplaysError> {
        self.inner
            .recv()
            .await
            .map_err(|_| RecvDisplaysError::Closed)
    }
}

/// Enumerates monitors with stable ids and notifies on change (spec 3.4).
pub trait Displays: Send + Sync + 'static {
    /// The current monitors in physical pixels (virtual-desktop space,
    /// so coordinates may be negative), each with its stable id, scale
    /// and primary flag. Stable ids survive reboots and replugging;
    /// the layout model keys links on them.
    fn enumerate(&self) -> Result<Vec<yoink_layout::Monitor>, DisplaysError>;

    /// One receiver per call. Events are debounced: one resolution or
    /// topology change yields exactly one event. Re-enumerate on each;
    /// the payload carries no detail.
    fn events(&self) -> DisplaysEvents;
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn displays_events_reports_empty_closed_and_queued() {
        let (tx, rx) = async_channel::unbounded::<()>();
        let events = DisplaysEvents::new(rx.clone());

        assert_eq!(events.try_recv(), Err(TryRecvDisplaysError::Empty));

        tx.try_send(()).unwrap();
        tx.try_send(()).unwrap();
        assert_eq!(events.try_recv(), Ok(()));
        // A clone shares the same queue rather than seeing a copy.
        assert_eq!(events.clone().try_recv(), Ok(()));
        assert_eq!(events.try_recv(), Err(TryRecvDisplaysError::Empty));

        drop(tx);
        drop(rx);
        assert_eq!(events.try_recv(), Err(TryRecvDisplaysError::Closed));

        // A fresh receiver on a closed channel reports Closed for both
        // the fallible and the awaiting read.
        let (_tx, rx) = async_channel::unbounded::<()>();
        let events = DisplaysEvents::new(rx);
        drop(_tx);
        assert_eq!(
            events.recv_blocking_for_test(),
            Err(RecvDisplaysError::Closed)
        );
    }

    impl DisplaysEvents {
        /// Test-only helper: the async `recv` without an executor.
        fn recv_blocking_for_test(&self) -> Result<(), RecvDisplaysError> {
            self.inner
                .recv_blocking()
                .map_err(|_| RecvDisplaysError::Closed)
        }
    }
}
