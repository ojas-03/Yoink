//! Congestion control that keeps the queue on the way short.
//!
//! Cursor positions share a connection with everything else we send. The
//! usual controllers speed up until a router drops something, which fills
//! its buffer first: on a 40 Mbit/s link a copied picture held the cursor
//! back by 230 ms for as long as it was on its way. [`ShortQueue`]
//! watches round trips instead. What one takes beyond the shortest seen
//! lately is time spent in a queue, and it sends only as much at a time
//! as keeps that near [`QUEUE`].

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn::congestion::{Controller, ControllerFactory};

/// The most queueing delay a transfer may add.
const QUEUE: Duration = Duration::from_millis(12);
/// Never fewer packets under way than this, so that a busy network slows
/// a transfer down but cannot stall it.
const MIN_PACKETS: u64 = 32;
/// Never more bytes under way than this; it takes a gigabit link with a
/// 100 ms round trip to need as much.
const MAX_WINDOW: u64 = 12 * 1024 * 1024;
/// The shortest round trip is the best of this span and the one before:
/// a notebook carried to another room gets a new one soon enough.
const BASE_SPAN: Duration = Duration::from_secs(10);
/// How many packets a round trip is judged by.
const SAMPLES: u32 = 8;
/// How often a long transfer holds back for one round trip. Its own queue
/// would otherwise pass for part of the way after a while.
const DRAIN_EVERY: Duration = Duration::from_secs(5);

/// Builds a [`ShortQueue`] for each connection.
#[derive(Debug, Default)]
pub struct ShortQueueConfig;

impl ControllerFactory for ShortQueueConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(ShortQueue::new(now, current_mtu))
    }
}

/// See the module documentation. After each change of the window it waits
/// one round trip for the change to show and only then measures. It takes
/// the fastest of [`SAMPLES`] packets, so a few late ones, as Wi-Fi likes
/// to produce, mean nothing.
#[derive(Debug, Clone)]
struct ShortQueue {
    mtu: u64,
    window: u64,
    /// The shortest round trip of this [`BASE_SPAN`] and the last one.
    base: [Duration; 2],
    base_since: Instant,
    /// Packets sent before this tell nothing about the current step.
    since: Instant,
    /// The measurement going on: packets seen and the fastest of them.
    /// `None` while the last change still has to show.
    measured: Option<(u32, Duration)>,
    /// Something had to wait for room in the window meanwhile.
    wanted_more: bool,
    /// When the queue was last let run empty.
    drained: Instant,
    /// It is being let run empty now.
    draining: bool,
}

impl ShortQueue {
    fn new(now: Instant, mtu: u16) -> Self {
        let mtu = u64::from(mtu);
        Self {
            mtu,
            window: MIN_PACKETS * mtu,
            base: [Duration::MAX; 2],
            base_since: now,
            since: now,
            measured: None,
            wanted_more: false,
            drained: now,
            draining: false,
        }
    }

    /// Changes the window and starts over: wait, then measure.
    fn resize(&mut self, now: Instant, window: u64) {
        self.window = window.clamp(MIN_PACKETS * self.mtu, MAX_WINDOW);
        self.since = now;
        self.measured = None;
        self.wanted_more = false;
    }

    /// A packet sent at `sent` arrived.
    fn acked(&mut self, now: Instant, sent: Instant, app_limited: bool) {
        let trip = now.saturating_duration_since(sent);
        if now.saturating_duration_since(self.base_since) > BASE_SPAN {
            self.base = [Duration::MAX, self.base[0]];
            self.base_since = now;
        }
        self.base[0] = self.base[0].min(trip);
        self.wanted_more |= !app_limited;
        if sent < self.since {
            return;
        }
        self.measured = match self.measured {
            None => {
                self.since = now;
                Some((0, Duration::MAX))
            }
            Some((seen, best)) if seen + 1 < SAMPLES => Some((seen + 1, best.min(trip))),
            Some((_, best)) => {
                self.adjust(now, best.min(trip));
                self.measured
            }
        };
    }

    /// With the current window a round trip takes `trip`: sets the window
    /// that leaves half of [`QUEUE`], as the link's speed is the same.
    fn adjust(&mut self, now: Instant, trip: Duration) {
        // The shortest round trip seen lately: the way itself, no queue.
        let base = self.base[0].min(self.base[1]);
        let queued = trip.saturating_sub(base);
        if self.draining {
            self.draining = false;
            self.drained = now;
            self.resize(now, self.window);
        } else if !self.wanted_more && queued <= QUEUE {
            // Little to send, so the queue is empty as it is.
            self.drained = now;
            self.resize(now, self.window);
        } else if now.saturating_duration_since(self.drained) > DRAIN_EVERY {
            self.draining = true;
            self.resize(now, self.window);
        } else if queued < QUEUE / 4 {
            // The link is not full yet.
            self.resize(now, self.window * 2);
        } else {
            let share = (base + QUEUE / 2).as_secs_f64() / trip.as_secs_f64();
            self.resize(now, (self.window as f64 * share.min(2.0)) as u64);
        }
    }
}

impl Controller for ShortQueue {
    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        _bytes: u64,
        app_limited: bool,
        _rtt: &quinn_proto::RttEstimator,
    ) {
        self.acked(now, sent, app_limited);
    }

    /// Lost packets: a buffer too small for [`QUEUE`], or just radio.
    fn on_congestion_event(
        &mut self,
        now: Instant,
        sent: Instant,
        _is_persistent_congestion: bool,
        _lost_bytes: u64,
    ) {
        // Once per change, however many packets it cost.
        if sent >= self.since {
            self.resize(now, self.window / 4 * 3);
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = u64::from(new_mtu);
        self.window = self.window.max(MIN_PACKETS * self.mtu);
    }

    fn window(&self) -> u64 {
        if self.draining {
            (self.window / 4).max(4 * self.mtu)
        } else {
            self.window
        }
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        MIN_PACKETS * self.mtu
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    const PACKET: u64 = 1_250;

    /// What a transfer did to a link, second by second.
    struct Second {
        /// Share of the link's capacity it used.
        used: f64,
        /// The longest a packet had to queue.
        queue: Duration,
    }

    /// Sends without a pause over a link of `mbit` with a buffer that
    /// never drops anything and `trip` of travel there and back. Like
    /// quinn, it spreads a window over a little less than a round trip.
    fn transfer(mbit: f64, trip: Duration, seconds: usize) -> Vec<Second> {
        let start = Instant::now();
        let mut control = ShortQueue::new(start, PACKET as u16);
        let per_packet = Duration::from_secs_f64(PACKET as f64 * 8.0 / (mbit * 1e6));
        let (mut now, mut free, mut paced) = (start, start, start);
        let mut smoothed = trip;
        let mut under_way: VecDeque<(Instant, Instant)> = VecDeque::new();
        let mut out: Vec<Second> = Vec::new();
        out.resize_with(seconds, || Second {
            used: 0.0,
            queue: Duration::ZERO,
        });
        loop {
            let room = (under_way.len() as u64 + 1) * PACKET <= control.window();
            let arrives = under_way.front().map(|(at, _)| *at);
            if room && arrives.is_none_or(|at| paced <= at.max(now)) {
                now = now.max(paced);
                let queue = free.saturating_duration_since(now);
                free = free.max(now) + per_packet;
                under_way.push_back((free + trip, now));
                let pace =
                    smoothed.as_secs_f64() * PACKET as f64 / (1.25 * control.window() as f64);
                paced = paced.max(now) + Duration::from_secs_f64(pace);
                let second = now.duration_since(start).as_secs() as usize;
                let Some(second) = out.get_mut(second) else {
                    return out;
                };
                second.queue = second.queue.max(queue);
                second.used += per_packet.as_secs_f64();
            } else if let Some((arrived, sent)) = under_way.pop_front() {
                now = now.max(arrived);
                smoothed = (smoothed * 7 + (now - sent)) / 8;
                control.acked(now, sent, false);
            }
        }
    }

    /// From poor Wi-Fi to a cable: once the speed is found the queue
    /// stays about as short as promised and the link is put to use.
    #[test]
    fn the_queue_stays_short_and_the_link_busy() {
        for (mbit, trip_us) in [
            (20.0, 6_000),
            (40.0, 6_000),
            (100.0, 4_000),
            (300.0, 5_000),
            (1_000.0, 500),
            (300.0, 25_000),
        ] {
            let seconds = transfer(mbit, Duration::from_micros(trip_us), 40);
            for (i, second) in seconds.iter().enumerate() {
                let bound = if i == 0 { 2 } else { 1 } * QUEUE + QUEUE / 2;
                let queue = second.queue;
                assert!(queue <= bound, "{mbit} Mbit/s, second {i}: {queue:?}");
            }
            let used = seconds[1..].iter().map(|s| s.used).sum::<f64>() / 39.0;
            assert!(used > 0.85, "{mbit} Mbit/s, {trip_us} us: {used:.2} used");
        }
    }

    /// Cursor traffic alone never fills the window and never shrinks it,
    /// however much the round trips jump about.
    #[test]
    fn light_traffic_leaves_the_window_alone() {
        let start = Instant::now();
        let mut control = ShortQueue::new(start, 1_200);
        for i in 0..5_000u64 {
            let sent = start + Duration::from_millis(4 * i);
            let trip = Duration::from_millis(3 + (i * 7) % 11);
            control.acked(sent + trip, sent, true);
        }
        assert_eq!(control.window(), control.initial_window());
    }

    /// Losses count once per change, and a transfer always keeps
    /// something under way.
    #[test]
    fn losses_slow_down_but_never_stall() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let mut control = ShortQueue::new(start, 1_200);
        control.resize(start, 1_000_000);
        for lost in 1..9 {
            control.on_congestion_event(ms(20), ms(lost), false, 1_200);
        }
        assert_eq!(control.window(), 750_000);
        for round in 1..100 {
            control.on_congestion_event(ms(20 * round + 20), ms(20 * round), true, 9_000);
        }
        assert_eq!(control.window(), MIN_PACKETS * 1_200);
    }
}
