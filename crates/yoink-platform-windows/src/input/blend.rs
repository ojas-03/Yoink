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

use std::collections::VecDeque;
use std::time::Duration;

/// After a raw report with nothing from the hook since, what is still
/// missing goes out this much later.
const CATCH_UP: Duration = Duration::from_millis(4);
/// Once the hand rests this long, every raw report has arrived. Windows
/// hands out what is left of a movement only 50 to 66 ms after its end.
const AT_REST: Duration = Duration::from_millis(120);
/// The hand has stopped: a report that is not held back would be here.
const STOPPED: Duration = Duration::from_millis(10);
/// Hook pixels below which a report teaches nothing about the scale.
const TELLING_PX: i32 = 4;
/// Weight of the newest report in the scale.
const NEWEST: f32 = 0.6;
/// A raw report this recent belongs to the movement going on, and so
/// does its scale.
const SAME_STROKE: Duration = Duration::from_millis(30);
/// Movements per raw report from which on Windows is holding reports
/// back, and below which it no longer is.
const HELD_BACK: f32 = 1.6;
const PROMPT: f32 = 1.25;

/// A movement of the parked cursor in pixels, as the mouse hook saw it.
/// The hook numbers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookMove {
    pub seq: u32,
    pub dx: i32,
    pub dy: i32,
}

/// A raw mouse report in counts. It tells all movements the hook had seen
/// by then, `seen` being the last of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawReport {
    pub seen: u32,
    pub dx: i32,
    pub dy: i32,
}

/// One direction, in raw counts unless said otherwise.
#[derive(Debug, Default, Clone, Copy)]
struct Axis {
    /// Passed on minus reported: how far ahead of the raw sum we are.
    lead: f32,
    /// Hook pixels no report tells yet.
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
        let back = self.debt.clamp(-self.share.abs(), self.share.abs());
        self.debt -= back;
        self.rest += px as f32 * scale - back;
        let whole = self.rest.trunc();
        self.rest -= whole;
        self.lead += whole;
        whole as i32
    }

    /// A report on `px` pixels in `events` movements.
    fn raw(&mut self, counts: i32, px: i32, scale: f32, events: usize) {
        self.lead -= counts as f32;
        self.since -= px as f32;
        self.debt = self.lead + self.rest - self.since * scale;
        self.share = self.debt / events.max(1) as f32;
    }

    /// To where the hand is: the last report, and at this scale the pixels
    /// seen since.
    fn hurry(&mut self, scale: f32) -> i32 {
        let by = (self.since * scale - self.lead).round();
        self.lead += by;
        (self.debt, self.rest) = (0.0, 0.0);
        by as i32
    }

    /// To where the last report left the hand.
    fn settle(&mut self) -> i32 {
        let by = (-self.lead).round();
        *self = Self {
            since: self.since,
            ..Self::default()
        };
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
    /// Movements no raw report tells yet, and how many one usually tells.
    pending: VecDeque<HookMove>,
    crowd: f32,
    /// Raw reports are held back, so the hook leads.
    leads: bool,
    /// When the hook and the raw input last had something.
    hook_at: Duration,
    raw_at: Duration,
    /// The scale of the last raw report that told one, and when.
    newest: Option<(f32, Duration)>,
}

impl Default for MotionBlend {
    fn default() -> Self {
        Self {
            x: Axis::default(),
            y: Axis::default(),
            scale: 1.0,
            pending: VecDeque::new(),
            crowd: 1.0,
            leads: false,
            hook_at: Duration::ZERO,
            raw_at: Duration::ZERO,
            newest: None,
        }
    }
}

fn some(dx: i32, dy: i32) -> Option<(i32, i32)> {
    (dx != 0 || dy != 0).then_some((dx, dy))
}

impl MotionBlend {
    /// The hook saw the cursor pushed. Returns the movement to pass on, if
    /// any.
    pub fn hooked(&mut self, moved: HookMove, now: Duration) -> Option<(i32, i32)> {
        self.hook_at = now;
        self.pending.push_back(moved);
        self.x.since += moved.dx as f32;
        self.y.since += moved.dy as f32;
        if !self.leads {
            return None;
        }
        some(
            self.x.hooked(moved.dx, self.scale),
            self.y.hooked(moved.dy, self.scale),
        )
    }

    /// Raw input reported. Returns the movement to pass on, if any.
    pub fn raw(&mut self, report: RawReport, now: Duration) -> Option<(i32, i32)> {
        self.raw_at = now;
        let (mut px, mut events) = ((0, 0), 0);
        while let Some(told) = self
            .pending
            .front()
            .filter(|moved| report.seen.wrapping_sub(moved.seq) as i32 >= 0)
        {
            px = (px.0 + told.dx, px.1 + told.dy);
            events += 1;
            self.pending.pop_front();
        }
        let (pixels, counts) = [(px.0, report.dx), (px.1, report.dy)]
            .into_iter()
            .filter(|(px, _)| *px != 0)
            .fold((0, 0), |(pixels, counts), (px, d)| {
                (pixels + px.abs(), counts + d.abs())
            });
        if pixels >= TELLING_PX && counts > 0 {
            let seen = (counts as f32 / pixels as f32).clamp(0.1, 10.0);
            self.scale += (seen - self.scale) * NEWEST;
            self.newest = Some((seen, now));
        }
        self.x.raw(report.dx, px.0, self.scale, events);
        self.y.raw(report.dy, px.1, self.scale, events);
        self.crowd += (events.min(16) as f32 - self.crowd) * 0.3;
        let led = self.leads;
        self.leads = self.crowd > if led { PROMPT } else { HELD_BACK };
        if led && self.leads {
            return None;
        }
        some(self.x.settle(), self.y.settle())
    }

    /// A button is about to go down or up, or the wheel to turn. Returns
    /// the movement to pass on first, so that it happens where the hand
    /// is and not where the last raw report left the cursor.
    pub fn hurry(&mut self, now: Duration) -> Option<(i32, i32)> {
        // Reports that are not held back are there already.
        if self.crowd <= PROMPT {
            return None;
        }
        let (scale, at) = self.newest?;
        if now.saturating_sub(at) > SAME_STROKE {
            return None;
        }
        some(self.x.hurry(scale), self.y.hurry(scale))
    }

    /// Call often. When the hand has stopped, or only raw input has
    /// something, returns what is still missing.
    pub fn settle(&mut self, now: Duration) -> Option<(i32, i32)> {
        let quiet = now.saturating_sub(self.hook_at);
        if !self.pending.is_empty() && quiet < AT_REST {
            // The report on these movements is yet to come. The cursor
            // does not wait for it.
            return if quiet < STOPPED {
                None
            } else {
                self.hurry(now)
            };
        }
        let due = quiet >= CATCH_UP && now.saturating_sub(self.raw_at) >= CATCH_UP;
        if !due || (self.x.lead.abs() < 0.5 && self.y.lead.abs() < 0.5) {
            return None;
        }
        (self.x.since, self.y.since) = (0.0, 0.0);
        self.pending.clear();
        some(self.x.settle(), self.y.settle())
    }

    /// Control came back or went elsewhere: nothing is owed any more.
    /// What was learned about the mouse stays.
    pub fn forget(&mut self) {
        (self.x, self.y) = (Axis::default(), Axis::default());
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// When Windows hands out raw reports.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Raw {
        /// As Windows 11 does it for a program in the background: with a
        /// movement at least 8 ms after the last report, telling all
        /// since then. What is left when the hand stops comes 50 to 66 ms
        /// later (measured on two PCs).
        Throttled,
        /// One per movement, before or after the hook gets it.
        First,
        Last,
        /// Only raw reports; the hook sees nothing move.
        Only,
    }

    fn moved(seq: u32, dx: i32) -> HookMove {
        HookMove { seq, dx, dy: 0 }
    }

    fn told(seen: u32, dx: i32) -> RawReport {
        RawReport { seen, dx, dy: 0 }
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
        /// The same when a button was pressed on the way.
        click_off: Option<f32>,
        /// The same from 12 ms after the hand stopped.
        wobble: f32,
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
        play(&mut blend, 1_000_000, raw, every, secs, &speed, None);
        play(&mut blend, 3_000_000, raw, every, secs, &speed, None)
    }

    fn play(
        blend: &mut MotionBlend,
        start: u64,
        raw: Raw,
        every: u64,
        secs: f32,
        speed: &dyn Fn(f32) -> f32,
        click: Option<u64>,
    ) -> Seen {
        let mut seen = Seen::default();
        let (mut hand, mut px_rest, mut waiting, mut last_raw) = (0f32, 0f32, 0, 0u64);
        let mut seq = 0;
        let (end, mut last_move) = ((secs * 1e6) as u64, 0);
        // Every half millisecond, and 250 ms on after the hand stops.
        for us in (0..end + 250_000).step_by(500) {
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
                    seen.note(blend.raw(told(seq, counts), now), hand);
                }
                if raw != Raw::Only && px != 0.0 {
                    seq += 1;
                    seen.note(blend.hooked(moved(seq, px as i32), now), hand);
                }
                match raw {
                    Raw::First => {}
                    Raw::Last => seen.note(blend.raw(told(seq, counts), now), hand),
                    Raw::Throttled | Raw::Only => waiting += counts,
                }
                last_move = us;
            }
            let flush = us >= last_move + 58_000;
            if waiting != 0 && (us == last_move && us >= last_raw + 8_000 || flush) {
                seen.note(blend.raw(told(seq, waiting), now), hand);
                (waiting, last_raw) = (0, us);
            }
            if click == Some(us) {
                seen.note(blend.hurry(now), hand);
                seen.click_off = Some((seen.total as f32 - hand).abs());
            }
            seen.note(blend.settle(now), hand);
            if us >= last_move + 12_000 {
                seen.wobble = seen.wobble.max((seen.total as f32 - hand).abs());
            }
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

    /// The last report comes late. Until then the cursor stays where the
    /// hand put it: it neither waits for the report nor goes back.
    #[test]
    fn the_cursor_is_there_when_the_hand_stops() {
        for every in [1_000, 2_000, 4_000] {
            for hundredths in 2..40 {
                let secs = hundredths as f32 / 100.0 + 0.003;
                // As people do it: speeding up, then slowing down.
                let counts = 300.0 + 40.0 * hundredths as f32;
                let human = move |t: f32| {
                    let p = t / secs;
                    counts / secs * 30.0 * (p * p - 2.0 * p * p * p + p * p * p * p)
                };
                let seen = stroke(Raw::Throttled, every, secs, human);
                let most = if secs < 0.08 { 3.0 } else { 1.5 };
                assert!(seen.wobble <= most, "{secs} s, every {every} us: {seen:?}");
                // As a wall does it.
                let seen = stroke(Raw::Throttled, every, secs, |_| 3000.0);
                assert!(
                    seen.wobble <= 3.0,
                    "sudden, {secs} s, every {every} us: {seen:?}"
                );
            }
        }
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

    /// A button that goes up in full swing: what the hook has seen counts,
    /// although raw input will only report it later (measured on a real
    /// PC: a quick drag ended up to 28 pixels short).
    #[test]
    fn a_button_in_full_swing_acts_where_the_hand_is() {
        for leads in [false, true] {
            for every in [1_000, 2_000] {
                for click in (45..85).map(|ms| ms * 1_000) {
                    let mut blend = MotionBlend::default();
                    play(
                        &mut blend,
                        1_000_000,
                        Raw::Throttled,
                        every,
                        0.6,
                        &swing,
                        None,
                    );
                    (blend.leads, blend.crowd) = (leads, if leads { 4.0 } else { 1.0 });
                    let speed = |t: f32| 6_000.0 * (t / 0.025).min(1.0);
                    let secs = click as f32 / 1e6 + 0.000_5;
                    let seen = play(
                        &mut blend,
                        3_000_000,
                        Raw::Throttled,
                        every,
                        secs,
                        &speed,
                        Some(click),
                    );
                    // One raw report is 48 counts at this speed.
                    let off = seen.click_off.unwrap();
                    assert!(off <= 3.0, "{off} off at {click} us, every {every} us");
                    assert_eq!(seen.total, seen.raw_total);
                }
            }
        }
    }

    /// Without a fresh raw report the hook's pixels say little about the
    /// distance: nothing is guessed.
    #[test]
    fn a_button_after_a_rest_moves_nothing() {
        // Reports held back a little, not enough for the hook to lead.
        let mut blend = MotionBlend {
            crowd: 1.5,
            ..MotionBlend::default()
        };
        let ms = Duration::from_millis;
        assert_eq!(blend.hooked(moved(1, 30), ms(1_000)), None);
        assert_eq!(blend.hurry(ms(1_001)), None);
        assert_eq!(blend.raw(told(1, 20), ms(1_002)), Some((20, 0)));
        blend.hooked(moved(2, 30), ms(2_000));
        assert_eq!(blend.hurry(ms(2_001)), None);
        assert_eq!(blend.raw(told(2, 20), ms(2_002)), Some((20, 0)));
        // Half a stroke later it does know.
        blend.crowd = 1.5;
        blend.hooked(moved(3, 30), ms(2_004));
        assert_eq!(blend.hurry(ms(2_005)), Some((20, 0)));
        assert_eq!(blend.hurry(ms(2_005)), None);
        assert_eq!(blend.raw(told(3, 21), ms(2_006)), Some((1, 0)));
        // The pixels of the next report are on their own again.
        blend.hooked(moved(4, -15), ms(2_007));
        assert_eq!(blend.hurry(ms(2_008)), Some((-11, 0)));
        assert_eq!(blend.raw(told(4, -10), ms(2_009)), Some((1, 0)));
    }

    /// The hook may see the next movement before a report is looked at.
    /// The report does not tell that one, so it stays passed on.
    #[test]
    fn a_report_tells_only_what_was_seen_by_then() {
        let mut blend = MotionBlend {
            crowd: 4.0,
            leads: true,
            ..MotionBlend::default()
        };
        let ms = Duration::from_millis;
        // The numbers run over in between.
        let seq = |k: u32| (u32::MAX - 1).wrapping_add(k);
        for k in 0..4 {
            let step = blend.hooked(moved(seq(k), 8), ms(1_000 + u64::from(k)));
            assert_eq!(step, Some((8, 0)));
        }
        assert_eq!(blend.raw(told(seq(2), 24), ms(1_004)), None);
        assert_eq!(blend.settle(ms(1_020)), None);
        assert_eq!(blend.raw(told(seq(3), 8), ms(1_060)), None);
        assert_eq!(blend.settle(ms(1_100)), None);
    }

    #[test]
    fn what_is_owed_ends_with_the_visit() {
        let mut blend = MotionBlend::default();
        let ms = Duration::from_millis;
        // Three movements per raw report: the hook leads.
        for i in 0..12 {
            for k in 0..3 {
                let seq = (i * 3 + k) as u32;
                blend.hooked(moved(seq, 10), ms(1_000 + i * 9 + k * 3));
            }
            blend.raw(told(i as u32 * 3 + 2, 30), ms(1_009 + i * 9));
        }
        let both = HookMove {
            dy: -5,
            ..moved(36, 10)
        };
        assert_eq!(blend.hooked(both, ms(1_120)), Some((10, -5)));
        blend.forget();
        assert_eq!(blend.settle(ms(1_200)), None);
        // On the next visit a report the hook knows nothing of counts too.
        for i in 0..3 {
            blend.hooked(moved(40 + i as u32, 10), ms(1_290 + i));
        }
        blend.forget();
        let late = RawReport {
            dy: -7,
            ..told(42, 40)
        };
        assert_eq!(
            blend.raw(late, ms(1_300)).or(blend.settle(ms(1_304))),
            Some((40, -7))
        );
        assert_eq!(blend.settle(ms(1_400)), None);
    }
}
