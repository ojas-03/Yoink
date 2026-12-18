//! Time sources. The engine reads time only through [`Clock`], so tests
//! can drive it with a controllable clock instead of sleeping (spec 4.3).

use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// A source of monotonic and wall-clock time.
pub trait Clock: Send + Sync + 'static {
    /// Monotonic milliseconds since an arbitrary epoch; never goes backwards.
    fn now_ms(&self) -> u64;

    /// Wall-clock seconds since the UNIX epoch (for timestamps only, never
    /// for timeouts).
    fn unix_secs(&self) -> u64;
}

/// The real clock. `now_ms` counts from the moment the clock was created.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock {
    /// The epoch `now_ms` is measured from.
    start: Instant,
}

impl SystemClock {
    /// Creates a clock whose monotonic time starts at zero now.
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        // Saturates after about 584 million years of uptime.
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn unix_secs(&self) -> u64 {
        // A system clock set before 1970 reports 0 instead of failing.
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since_epoch| since_epoch.as_secs())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::sync::Arc;

    /// 2020-09-13T12:26:40Z. Any machine running these tests is later.
    const UNIX_SECS_2020: u64 = 1_600_000_000;
    /// 2100-01-01T00:00:00Z.
    const UNIX_SECS_2100: u64 = 4_102_444_800;

    #[test]
    fn system_clock_is_monotonic_and_reports_plausible_unix_time() {
        let clock = SystemClock::new();
        let mut previous = clock.now_ms();
        // A fresh clock starts near zero, not at some large OS uptime.
        assert!(previous < 60_000, "now_ms started at {previous}");
        for _ in 0..10_000 {
            let now = clock.now_ms();
            assert!(now >= previous, "went backwards: {previous} -> {now}");
            previous = now;
        }

        let unix = clock.unix_secs();
        assert!(unix > UNIX_SECS_2020, "unix_secs was {unix}");
        assert!(unix < UNIX_SECS_2100, "unix_secs was {unix}");

        // Usable as a shared trait object from another thread.
        let shared: Arc<dyn Clock> = Arc::new(SystemClock::default());
        let other = Arc::clone(&shared);
        let from_thread = std::thread::spawn(move || (other.now_ms(), other.unix_secs()))
            .join()
            .unwrap();
        assert!(shared.now_ms() >= from_thread.0);
        assert!(from_thread.1 > UNIX_SECS_2020);
    }
}
