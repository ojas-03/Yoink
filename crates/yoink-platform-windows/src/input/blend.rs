//! Full-rate motion while another PC is controlled (ADR 0019).
//!
//! Raw input tells exactly how far the hand moved, but Windows 11 hands it
//! to a program that is not in front only every 8 ms. The mouse hook sees
//! every movement at once, but after pointer speed and acceleration. The
//! blend takes the best of both: raw input decides how far the cursor
//! goes, the hook when. Each movement the hook sees is passed on at once,
//! scaled to raw counts by what the last reports taught; each raw report
//! then settles the sum. Where every movement gets its own raw report,
//! those are used as they are.

use std::time::Duration;

/// After a raw report with nothing from the hook since, what is still
/// missing goes out this much later.
const CATCH_UP: Duration = Duration::from_millis(4);
/// Once the hand rests this long, every raw report has arrived.
const AT_REST: Duration = Duration::from_millis(24);
/// Hook pixels below which a report teaches nothing about the scale.
const TELLING_PX: f32 = 4.0;
/// Weight of the newest report in the scale.
const NEWEST: f32 = 0.6;
/// Movements per raw report from which on Windows is holding reports
/// back, and below which it no longer is.
const HELD_BACK: f32 = 1.6;
const PROMPT: f32 = 1.25;

/// One direction, in raw counts unless said otherwise.
#[derive(Debug, Default, Clone, Copy)]
struct Axis {
    /// Passed on minus reported: how far ahead of the raw sum we are.
    lead: f32,
    /// Hook pixels since the last raw report.
    since: f32,
    /// The part of `lead` known to be wrong, taken back bit by bit.
    debt: f32,
    share: f32,
    /// Not passed on yet: less than one count.
    rest: f32,
}

impl Axis {
    fn hooked(&mut self, px: i32, scale: f32) -> i32 {
        if px == 0 {
            return 0;
        }
        self.since += px as f32;
        let back = self.debt.clamp(-self.share.abs(), self.share.abs());
        self.debt -= back;
        self.rest += px as f32 * scale - back;
        let whole = self.rest.trunc();
        self.rest -= whole;
        self.lead += whole;
        whole as i32
    }

    fn raw(&mut self, counts: i32, events: u32) {
        let before = self.lead;
        self.lead -= counts as f32;
        // The report may cover a little more or less than what the hook
        // has shown: only an error seen before and after it is one.
        self.debt = 0f32.clamp(self.lead.min(before), self.lead.max(before));
        self.share = self.debt / events.max(1) as f32;
        self.since = 0.0;
    }

    /// Whatever is missing or too much.
    fn settle(&mut self) -> i32 {
        let by = (-self.lead).round();
        *self = Self::default();
        by as i32
    }
}

/// See the module documentation.
#[derive(Debug)]
pub struct MotionBlend {
    x: Axis,
    y: Axis,
    /// Raw counts per hook pixel.
    scale: f32,
    /// Hook movements since the last raw report, and how many there
    /// usually are.
    events: u32,
    crowd: f32,
    /// Raw reports are held back, so the hook leads.
    leads: bool,
    /// When the hook and the raw input last had something.
    hook_at: Duration,
    raw_at: Duration,
}

impl Default for MotionBlend {
    fn default() -> Self {
        Self {
            x: Axis::default(),
            y: Axis::default(),
            scale: 1.0,
            events: 0,
            crowd: 1.0,
            leads: false,
            hook_at: Duration::ZERO,
            raw_at: Duration::ZERO,
        }
    }
}

fn some(dx: i32, dy: i32) -> Option<(i32, i32)> {
    (dx != 0 || dy != 0).then_some((dx, dy))
}

impl MotionBlend {
    /// The hook saw the cursor pushed by this many pixels. Returns the
    /// movement to pass on, if any.
    pub fn hooked(&mut self, dx: i32, dy: i32, now: Duration) -> Option<(i32, i32)> {
        self.hook_at = now;
        self.events += 1;
        if self.leads {
            return some(self.x.hooked(dx, self.scale), self.y.hooked(dy, self.scale));
        }
        self.x.since += dx as f32;
        self.y.since += dy as f32;
        None
    }

    /// Raw input reported this many counts. Returns the movement to pass
    /// on, if any.
    pub fn raw(&mut self, dx: i32, dy: i32, now: Duration) -> Option<(i32, i32)> {
        self.raw_at = now;
        let (px, counts) = [(&self.x, dx), (&self.y, dy)]
            .into_iter()
            .filter(|(axis, _)| axis.since != 0.0)
            .fold((0.0, 0.0), |(px, counts), (axis, d)| {
                (px + axis.since.abs(), counts + d.abs() as f32)
            });
        if px >= TELLING_PX && counts > 0.0 {
            let seen = (counts / px).clamp(0.1, 10.0);
            self.scale += (seen - self.scale) * NEWEST;
        }
        self.x.raw(dx, self.events);
        self.y.raw(dy, self.events);
        self.crowd += (self.events.min(16) as f32 - self.crowd) * 0.3;
        self.events = 0;
        let led = self.leads;
        self.leads = self.crowd > if led { PROMPT } else { HELD_BACK };
        if led && self.leads {
            return None;
        }
        some(self.x.settle(), self.y.settle())
    }

    /// Call often. When the hand rests, or only raw input has something,
    /// returns what is still missing.
    pub fn settle(&mut self, now: Duration) -> Option<(i32, i32)> {
        let quiet = now.saturating_sub(self.hook_at);
        let due = if self.events == 0 {
            quiet >= CATCH_UP && now.saturating_sub(self.raw_at) >= CATCH_UP
        } else {
            quiet >= AT_REST
        };
        if !due || (self.x.lead.abs() < 0.5 && self.y.lead.abs() < 0.5) {
            return None;
        }
        self.events = 0;
        some(self.x.settle(), self.y.settle())
    }

    /// Control came back or went elsewhere: nothing is owed any more.
    /// What was learned about the mouse stays.
    pub fn forget(&mut self) {
        (self.x, self.y, self.events) = (Axis::default(), Axis::default(), 0);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// When Windows hands out raw reports.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Raw {
        /// One for everything since the last, at least 8 ms apart.
        Throttled,
        /// One per movement, before or after the hook gets it.
        First,
        Last,
        /// Only raw reports; the hook sees nothing move.
        Only,
    }

    /// Windows' pointer acceleration, roughly: slow hands are slowed
    /// down, quick ones sped up.
    fn accelerated(speed: f32) -> f32 {
        0.6 + 1.4 * (speed / 6000.0).min(1.0)
    }

    #[derive(Debug, Default)]
    struct Seen {
        /// Movements passed on, and the largest one against the hand.
        steps: usize,
        backwards: i32,
        /// Farthest from where the hand was at any moment.
        off: f32,
        total: i32,
        raw_total: i32,
    }

    impl Seen {
        fn note(&mut self, step: Option<(i32, i32)>, hand: f32) {
            if let Some((dx, dy)) = step {
                assert_eq!(dy, 0);
                self.steps += 1;
                self.total += dx;
                self.backwards = self.backwards.max(-dx);
            }
            self.off = self.off.max((self.total as f32 - hand).abs());
        }
    }

    /// Plays a stroke of `secs` at `speed(t)` counts a second, reported
    /// every `every` microseconds, on a blend that has seen one before.
    fn stroke(raw: Raw, every: u64, secs: f32, speed: impl Fn(f32) -> f32) -> Seen {
        let mut blend = MotionBlend::default();
        play(&mut blend, 1_000_000, raw, every, secs, &speed);
        play(&mut blend, 3_000_000, raw, every, secs, &speed)
    }

    fn play(
        blend: &mut MotionBlend,
        start: u64,
        raw: Raw,
        every: u64,
        secs: f32,
        speed: &dyn Fn(f32) -> f32,
    ) -> Seen {
        let mut seen = Seen::default();
        let (mut hand, mut px_rest, mut waiting, mut last_raw) = (0f32, 0f32, 0, 0u64);
        let end = (secs * 1e6) as u64;
        // Every half millisecond, and 60 ms on after the hand stops.
        for us in (0..end + 60_000).step_by(500) {
            let now = Duration::from_micros(start + us);
            if us < end && us % every == 0 {
                let v = speed(us as f32 / 1e6);
                let before = hand.floor();
                hand += v * every as f32 / 1e6;
                let counts = (hand.floor() - before) as i32;
                px_rest += counts as f32 * accelerated(v);
                let px = px_rest.trunc();
                px_rest -= px;
                seen.raw_total += counts;
                if raw == Raw::First {
                    seen.note(blend.raw(counts, 0, now), hand);
                }
                if raw != Raw::Only && px != 0.0 {
                    seen.note(blend.hooked(px as i32, 0, now), hand);
                }
                match raw {
                    Raw::First => {}
                    Raw::Last => seen.note(blend.raw(counts, 0, now), hand),
                    Raw::Throttled | Raw::Only => waiting += counts,
                }
            }
            if waiting != 0 && us >= last_raw + 8_000 {
                seen.note(blend.raw(waiting, 0, now), hand);
                (waiting, last_raw) = (0, us);
            }
            seen.note(blend.settle(now), hand);
        }
        seen
    }

    /// A quick stroke that starts and ends slowly.
    fn swing(t: f32) -> f32 {
        5000.0 * (std::f32::consts::PI * t / 0.6).sin().max(0.0)
    }

    #[test]
    fn raw_input_decides_how_far() {
        for raw in [Raw::Throttled, Raw::First, Raw::Last, Raw::Only] {
            for every in [1_000, 2_000, 8_000] {
                let seen = stroke(raw, every, 0.6, swing);
                assert_eq!(seen.total, seen.raw_total, "{raw:?}, every {every} us");
                let slow = stroke(raw, every, 1.0, |_| 90.0);
                assert_eq!(
                    slow.total, slow.raw_total,
                    "slow, {raw:?}, every {every} us"
                );
            }
        }
    }

    #[test]
    fn held_back_reports_do_not_hold_back_the_cursor() {
        // 300 movements in 0.6 s; the raw reports alone are 75.
        let seen = stroke(Raw::Throttled, 2_000, 0.6, swing);
        assert!(seen.steps > 260, "{seen:?}");
        // At full speed one raw report is 40 counts.
        assert!(seen.off < 24.0, "{seen:?}");
    }

    #[test]
    fn the_cursor_does_not_twitch_back_when_the_hand_stops() {
        for every in [1_000, 2_000] {
            let seen = stroke(Raw::Throttled, every, 0.6, swing);
            assert!(seen.backwards <= 1, "every {every} us: {seen:?}");
        }
        // An abrupt stop at full speed is the worst case.
        let seen = stroke(Raw::Throttled, 2_000, 0.2, |_| 4000.0);
        assert!(seen.backwards <= 3, "{seen:?}");
    }

    /// Yoink's window in front, Windows 10, or a mouse that reports only
    /// 125 times a second anyway.
    #[test]
    fn prompt_reports_are_used_as_they_are() {
        for (raw, every) in [
            (Raw::First, 1_000),
            (Raw::Last, 1_000),
            (Raw::First, 8_000),
            (Raw::Last, 8_000),
            (Raw::Throttled, 8_000),
        ] {
            let seen = stroke(raw, every, 0.6, swing);
            assert_eq!(seen.backwards, 0, "{raw:?}, every {every} us: {seen:?}");
            // At full speed one report is 5 counts at 1000 a second and
            // 40 at 125 a second.
            let one = 5.2 * every as f32 / 1_000.0 + 1.0;
            assert!(seen.off <= one, "{raw:?}, every {every} us: {seen:?}");
        }
    }

    #[test]
    fn what_is_owed_ends_with_the_visit() {
        let mut blend = MotionBlend::default();
        let ms = Duration::from_millis;
        // Three movements per raw report: the hook leads.
        for i in 0..12 {
            for k in 0..3 {
                blend.hooked(10, 0, ms(1_000 + i * 9 + k * 3));
            }
            blend.raw(30, 0, ms(1_009 + i * 9));
        }
        assert_eq!(blend.hooked(10, -5, ms(1_120)), Some((10, -5)));
        blend.forget();
        assert_eq!(blend.settle(ms(1_200)), None);
        // On the next visit a report the hook knows nothing of counts too.
        for i in 0..3 {
            blend.hooked(10, 0, ms(1_290 + i));
        }
        blend.forget();
        assert_eq!(
            blend.raw(40, -7, ms(1_300)).or(blend.settle(ms(1_304))),
            Some((40, -7))
        );
        assert_eq!(blend.settle(ms(1_400)), None);
    }
}
