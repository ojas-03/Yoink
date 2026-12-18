//! A [`Clock`] that only moves when a test tells it to, so tests never
//! depend on timing sleeps (spec 4.3).

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use yoink_platform::Clock;

/// Nanoseconds per millisecond.
const NANOS_PER_MILLI: u64 = 1_000_000;
/// Nanoseconds per second.
const NANOS_PER_SEC: u64 = 1_000_000_000;

/// A manually advanced clock. It can be shared between threads; every
/// holder sees the same time.
#[derive(Debug)]
pub struct FakeClock {
    /// Wall-clock time, in UNIX seconds, at the moment of creation.
    initial_unix_secs: u64,
    /// Nanoseconds advanced since creation. Kept in nanoseconds so that
    /// sub-millisecond steps accumulate; saturates after about 584 years.
    elapsed_nanos: AtomicU64,
}

impl FakeClock {
    /// Starts at `now_ms() == 0` and the given wall-clock time.
    pub fn new(initial_unix_secs: u64) -> Self {
        Self {
            initial_unix_secs,
            elapsed_nanos: AtomicU64::new(0),
        }
    }

    /// Moves both the monotonic and the wall clock forward.
    pub fn advance(&self, by: Duration) {
        let step = u64::try_from(by.as_nanos()).unwrap_or(u64::MAX);
        // Saturating add as a compare-and-swap loop, so concurrent calls
        // never lose a step.
        let mut current = self.elapsed_nanos.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_add(step);
            match self.elapsed_nanos.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.elapsed_nanos.load(Ordering::SeqCst) / NANOS_PER_MILLI
    }

    fn unix_secs(&self) -> u64 {
        let elapsed_secs = self.elapsed_nanos.load(Ordering::SeqCst) / NANOS_PER_SEC;
        self.initial_unix_secs.saturating_add(elapsed_secs)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::sync::Arc;

    const START: u64 = 1_700_000_000;

    #[test]
    fn fake_clock_advances_monotonic_and_wall_time() {
        let clock = Arc::new(FakeClock::new(START));
        assert_eq!(clock.now_ms(), 0);
        assert_eq!(clock.unix_secs(), START);
        // Time stands still until the test moves it.
        assert_eq!(clock.now_ms(), 0);

        clock.advance(Duration::from_millis(250));
        assert_eq!(clock.now_ms(), 250);
        assert_eq!(clock.unix_secs(), START);

        // The wall clock moves by whole elapsed seconds.
        clock.advance(Duration::from_millis(750));
        assert_eq!(clock.now_ms(), 1_000);
        assert_eq!(clock.unix_secs(), START + 1);

        clock.advance(Duration::from_millis(2_500));
        assert_eq!(clock.now_ms(), 3_500);
        assert_eq!(clock.unix_secs(), START + 3);

        clock.advance(Duration::ZERO);
        assert_eq!(clock.now_ms(), 3_500);

        // Sub-millisecond steps accumulate instead of being dropped.
        for _ in 0..4 {
            clock.advance(Duration::from_micros(250));
        }
        assert_eq!(clock.now_ms(), 3_501);

        // A reader on another thread sees the time the test set, through
        // the trait object the engine will hold.
        let shared: Arc<dyn Clock> = clock.clone();
        let reader = Arc::clone(&shared);
        let seen = std::thread::spawn(move || (reader.now_ms(), reader.unix_secs()))
            .join()
            .unwrap();
        assert_eq!(seen, (3_501, START + 3));

        // Advancing from another thread is visible to every holder.
        let writer = Arc::clone(&clock);
        std::thread::spawn(move || writer.advance(Duration::from_millis(1_499)))
            .join()
            .unwrap();
        assert_eq!(shared.now_ms(), 5_000);
        assert_eq!(shared.unix_secs(), START + 5);

        // An absurd step saturates instead of wrapping backwards.
        clock.advance(Duration::MAX);
        let far = clock.now_ms();
        assert!(far > 5_000);
        clock.advance(Duration::from_secs(1));
        assert_eq!(clock.now_ms(), far);
        assert!(clock.unix_secs() > START + 5);
    }
}
