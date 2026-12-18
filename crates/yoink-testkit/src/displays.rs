//! A scriptable [`Displays`] fake (spec 3.4): tests set the monitor set
//! and inject change events by hand, so multi-device simulations never
//! touch real display hardware.

use std::sync::RwLock;

use yoink_layout::Monitor;
use yoink_platform::{Displays, DisplaysError, DisplaysEvents};

/// A fake [`Displays`]: a scripted monitor set plus an event queue the
/// test drives explicitly.
#[derive(Debug)]
pub struct FakeDisplays {
    /// The set [`Displays::enumerate`] currently reports.
    monitors: RwLock<Vec<Monitor>>,
    /// Produces change notifications.
    events_tx: async_channel::Sender<()>,
    /// The single queue every `events()` call clones.
    events_rx: async_channel::Receiver<()>,
}

impl FakeDisplays {
    /// A fake reporting `monitors`.
    pub fn new(monitors: Vec<Monitor>) -> Self {
        let (events_tx, events_rx) = async_channel::unbounded();
        Self {
            monitors: RwLock::new(monitors),
            events_tx,
            events_rx,
        }
    }

    /// Replaces the monitor set and queues one change event, as the OS
    /// would after a topology change.
    pub fn set_monitors(&self, monitors: Vec<Monitor>) {
        *self.monitors.write().unwrap_or_else(|p| p.into_inner()) = monitors;
        let _ = self.events_tx.try_send(());
    }

    /// Queues a change event without touching the monitor set — as when
    /// only a resolution or DPI changed.
    pub fn notify_changed(&self) {
        let _ = self.events_tx.try_send(());
    }
}

impl Displays for FakeDisplays {
    fn enumerate(&self) -> Result<Vec<Monitor>, DisplaysError> {
        Ok(self
            .monitors
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone())
    }

    fn events(&self) -> DisplaysEvents {
        DisplaysEvents::new(self.events_rx.clone())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use yoink_layout::{MonitorId, PxRect};
    use yoink_platform::TryRecvDisplaysError;

    /// A monitor with a made-up stable id.
    fn monitor(id: &str, left: i32, top: i32, right: i32, bottom: i32) -> Monitor {
        Monitor {
            id: MonitorId(id.to_string()),
            rect: PxRect {
                left,
                top,
                right,
                bottom,
            },
            scale_percent: 100,
            primary: false,
        }
    }

    #[test]
    fn fake_displays_reports_changes() {
        let displays = FakeDisplays::new(vec![monitor("m1", 0, 0, 1920, 1080)]);
        let events = displays.events();

        // The scripted set is reported verbatim and nothing is queued.
        assert_eq!(displays.enumerate().unwrap().len(), 1);
        assert_eq!(events.try_recv(), Err(TryRecvDisplaysError::Empty));

        // A new set is reported AND notified, like a real replug.
        displays.set_monitors(vec![
            monitor("m1", 0, 0, 1920, 1080),
            monitor("m2", -2560, 0, 0, 1440),
        ]);
        let monitors = displays.enumerate().unwrap();
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[1].id, MonitorId("m2".to_string()));
        assert!(monitors[1].rect.is_valid());
        assert_eq!(events.try_recv(), Ok(()));
        assert_eq!(events.try_recv(), Err(TryRecvDisplaysError::Empty));

        // An injected event arrives without touching the set.
        displays.notify_changed();
        assert_eq!(events.try_recv(), Ok(()));
        assert_eq!(displays.enumerate().unwrap().len(), 2);

        // A second `events()` receiver shares the one queue: the event
        // goes to whichever clone reads it, not both.
        let other = displays.events();
        displays.notify_changed();
        match (events.try_recv(), other.try_recv()) {
            (Ok(()), Err(TryRecvDisplaysError::Empty))
            | (Err(TryRecvDisplaysError::Empty), Ok(())) => {}
            pair => panic!("expected the shared queue to split events, got {pair:?}"),
        }

        // Dropping the fake closes the queue.
        drop(displays);
        assert_eq!(events.try_recv(), Err(TryRecvDisplaysError::Closed));
    }
}
