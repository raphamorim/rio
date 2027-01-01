//! Per-stream OSC 8635 pacing. Only allocated on a negotiated host's first request.
use crate::time::{Duration, Instant};

const SLACK_US: u32 = 2000;

#[derive(Default, Debug)]
pub(super) struct FrameClock {
    pub deadline: Option<Instant>,
    // Separate from the normal deadline so a new request still wakes the renderer.
    recovery: Option<Instant>,
    remaining: u8,
    previous: Option<Instant>,
    previous_target: Option<Instant>,
    sent: Option<Instant>,
    // Three cycles of up to eight intervals, most recent first.
    gaps: [u32; 24],
    // Bit i marks a gap known to cover exactly one native refresh.
    single_ticks: u8,
    nominal: u32,
    samples: u32,
    late: u32,
    costs: [u32; 8],
    cost_index: usize,
}

impl FrameClock {
    pub fn requested(&mut self, now: Instant) {
        self.deadline = None;
        if let Some(sent) = self.sent.take() {
            let elapsed = now.saturating_duration_since(sent);
            // Only a prompt follow-up request is evidence of preparation cost.
            // Idle user time must not permanently move delivery earlier.
            let cost = if elapsed <= Duration::from_millis(12) {
                elapsed.as_micros() as u32
            } else {
                0
            };
            self.costs[self.cost_index] = cost;
            self.cost_index = (self.cost_index + 1) % self.costs.len();
        }
    }

    pub fn timer_fired(&mut self, now: Instant) {
        if let Some(at) = self.deadline.take() {
            let slip = now.saturating_duration_since(at).as_micros().min(4000) as u32;
            self.late = (self.late * 3 / 4).max(slip);
        }
    }

    pub fn recovery_due(&self, now: Instant) -> bool {
        // A late watchdog can race the snapshot that ends the stall.
        self.recovery
            .is_some_and(|at| now >= at && now - at < Duration::from_millis(2))
    }

    pub fn arm_recovery(&mut self, now: Instant) -> Option<Instant> {
        self.recovery = None;
        let origin = self.previous?;
        while self.remaining > 0 {
            let period = 5 - self.remaining;
            self.remaining -= 1;
            let delay = (self.nominal * u32::from(period)).saturating_sub(self.reserve());
            let at = origin + Duration::from_micros(delay.into());
            // Skip missed slots instead of bursting after a late wakeup.
            if at >= now + Duration::from_micros((self.nominal / 2).into()) {
                self.recovery = Some(at);
                break;
            }
        }
        self.recovery
    }

    pub fn stop_recovery(&mut self) {
        self.recovery = None;
        self.remaining = 0;
    }

    pub fn delivered(&mut self, now: Instant) {
        self.deadline = None;
        self.sent = Some(now);
    }

    fn reserve(&self) -> u32 {
        // React to a single slow submission for one frame. Two slow samples
        // in the window justify carrying that cost forward.
        let mut largest = 0;
        let mut second = 0;
        for cost in self.costs {
            second = second.max(largest.min(cost));
            largest = largest.max(cost);
        }
        let latest =
            self.costs[(self.cost_index + self.costs.len() - 1) % self.costs.len()];
        SLACK_US + latest.max(second).max(1000) + self.late
    }

    fn repeating_gap(&self) -> Option<u32> {
        // Require three matching cycles, including their phase. An isolated
        // missed refresh must never make the next forecast longer.
        // A nonuniform cycle must include the first gap that differs
        // from the newest one. No longer cycle can be complete after the
        // first missing sample: the history is filled newest first.
        let first = self.gaps[1..8]
            .iter()
            .position(|v| v.abs_diff(self.gaps[0]) > 1000)?
            + 2;
        for n in first..=8 {
            if self.gaps[3 * n - 1] == 0 {
                break;
            }
            let history = &self.gaps[..3 * n];
            if history[n..]
                .iter()
                .zip(history)
                .all(|(a, b)| a.abs_diff(*b) <= 750)
            {
                return Some(history[n - 1]);
            }
        }
        None
    }

    pub fn schedule(
        &mut self,
        now: Instant,
        nominal_us: u32,
        independent: bool,
        sample: Option<(Instant, u8)>,
    ) -> Option<Instant> {
        let target = sample.map(|(at, _)| at);
        let ticks = sample
            .filter(|(at, _)| {
                *at > now && *at - now <= Duration::from_micros(nominal_us.into())
            })
            .map_or(0, |(_, ticks)| ticks);
        let gap = self.previous.map(|t| now.saturating_duration_since(t));
        if self.deadline.is_some()
            && (!independent || gap.is_some_and(|d| d < Duration::from_millis(3)))
        {
            return self.deadline;
        }
        self.stop_recovery();
        let missed = self.deadline.take().is_some();
        if self.nominal.abs_diff(nominal_us) > 1000
            || gap.is_some_and(|d| d >= Duration::from_millis(100))
        {
            *self = Self::default();
        } else if let Some(d) = gap.filter(|d| *d >= Duration::from_millis(3)) {
            self.samples = self.samples.wrapping_add(1);
            self.gaps.rotate_right(1);
            // With a constant nominal period, subtracting targets cancels
            // that period and removes main-thread dispatch jitter.
            let cadence = target
                .filter(|_| ticks != 0)
                .zip(self.previous_target)
                .filter(|_| self.nominal == nominal_us)
                .map(|(next, prior)| next.saturating_duration_since(prior))
                .filter(|delta| {
                    *delta >= Duration::from_millis(3)
                        && *delta < Duration::from_millis(100)
                })
                .map(|delta| delta.as_micros() as u32);
            // Two observed ticks in one nominal period expose a hidden
            // upshift. Three is a saturated count and cannot be divided.
            self.single_ticks =
                (self.single_ticks << 1) | u8::from(ticks == 1 && cadence.is_some());
            self.gaps[0] = match cadence {
                Some(us) if ticks == 2 && us.abs_diff(nominal_us) <= 1000 => us / 2,
                Some(us) => us,
                None => d.as_micros() as u32,
            };
        }
        self.previous_target = target.filter(|_| ticks != 0);
        self.previous = Some(now);
        self.nominal = nominal_us;
        // An independent refresh arrived before the timer. Release this
        // request now, retaining the short observation for the next forecast.
        if missed || !(3000..=40000).contains(&nominal_us) {
            return None;
        }
        // A native tick count exposes skipped refreshes. Require a run
        // of short gaps here: alternating 8/16 ms also produces three
        // short gaps in five, but the next long gap needs a timed reply.
        // Snapshot-only hosts still need tolerance for a skipped refresh.
        let fast = |us: &u32| (3000..=10000).contains(us);
        let upshift = if ticks != 0 {
            self.gaps[..3].iter().all(fast)
        } else {
            self.gaps[..2].iter().all(fast)
                || (self.gaps[..2].iter().any(fast)
                    && self.gaps[..5].iter().filter(|v| fast(v)).count() >= 3)
        };
        if nominal_us <= 10000 || upshift {
            return None;
        }
        let mut shortest = nominal_us;
        for (i, &observed) in self.gaps[..8].iter().enumerate() {
            if observed == 0 {
                break;
            }
            shortest = shortest.min(observed);
            // Without clean refreshes a longer gap can hide a short refresh
            // followed by a normal one. A single measured native tick
            // rules that out for this particular gap, even on later calls.
            if !independent
                && self.single_ticks & (1 << i) == 0
                && observed > nominal_us + nominal_us / 3
                && observed < nominal_us * 2
            {
                shortest = shortest.min(observed - nominal_us);
            }
        }
        let prediction = self
            .repeating_gap()
            .filter(|&us| us <= nominal_us || (independent && us <= 64000));
        let mut period = prediction.unwrap_or(shortest);
        // An event-driven client can otherwise remain locked to every
        // other refresh indefinitely after a rate change. A single observed
        // tick rules out a skipped opportunity without probing early.
        if !independent
            && ticks != 1
            && self.samples != 0
            && self.samples % 16 == 0
            && prediction.is_none()
        {
            period = period.min(nominal_us / 2);
        }
        // One half-period sample biases eight forecasts. When the other
        // seven match the nominal cadence, spend 1 ms of fixed slack on
        // freshness. Keep measured costs and cap at any native target.
        if !independent
            && prediction.is_none()
            && shortest.abs_diff(nominal_us / 2) <= 750
            && self.gaps[..8]
                .iter()
                .filter(|&&gap| gap.abs_diff(nominal_us) > 750)
                .count()
                == 1
        {
            period += 1000;
        }
        if let Some(at) = target {
            let left = at
                .saturating_duration_since(now)
                .as_micros()
                .min(u32::MAX as u128) as u32;
            // A short forecast can fit inside the nominal target even when
            // dispatch has already consumed its slack. If timers also ran
            // late, pull it forward by at most the observed timer slip.
            if ticks != 0 && period <= 10000 && self.late != 0 {
                let elapsed = nominal_us.saturating_sub(left);
                let advance = elapsed.saturating_sub(SLACK_US).min(self.late);
                period = period.saturating_sub(advance);
            }
            period = period.min(left);
        }
        let delay = period.saturating_sub(self.reserve());
        if delay < 1000 {
            return None;
        }
        if !independent {
            self.remaining = 3;
        }
        self.deadline = Some(now + Duration::from_micros(delay.into()));
        self.deadline
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Duration as D;
    #[test]
    fn short_gaps_cost_and_idle_reset() {
        let mut clock = FrameClock::default();
        let t = Instant::now();
        let ms = Duration::from_millis;
        assert_eq!(clock.schedule(t, 16000, true, None), Some(t + ms(13)));
        clock.delivered(t + ms(13));
        clock.requested(t + ms(18));
        assert_eq!(
            clock.schedule(t + ms(32), 16000, true, None),
            Some(t + ms(41))
        );
        clock.delivered(t + ms(41));
        clock.requested(t + ms(42));
        assert_eq!(
            clock.schedule(t + ms(48), 16000, true, None),
            Some(t + ms(61))
        );
        clock.delivered(t + ms(61));
        clock.requested(t + ms(62));
        assert_eq!(clock.schedule(t + ms(200), 0, true, None), None);
        assert_eq!(
            clock.schedule(t + ms(208), 16000, true, None),
            Some(t + ms(221))
        );
    }

    #[test]
    fn recognizes_rotated_cycles_and_drops_a_broken_forecast() {
        for period in 2..=8 {
            for phase in 0..period {
                let mut clock = FrameClock::default();
                for (i, gap) in clock.gaps.iter_mut().enumerate() {
                    let base = if (i + phase) % period == 0 {
                        8000
                    } else {
                        16000
                    };
                    *gap = base + (i * 37 % 500) as u32;
                }
                assert_eq!(clock.repeating_gap(), Some(clock.gaps[period - 1]));
                clock.gaps[0] = 30000;
                assert_eq!(clock.repeating_gap(), None);
            }
        }
    }

    #[test]
    fn native_alternation_keeps_the_long_phase_timed() {
        let mut clock = FrameClock::default();
        let mut now = Instant::now();
        for i in 0..=12 {
            now += D::from_millis(if i % 2 == 0 { 8 } else { 16 });
            let target = now + D::from_millis(16);
            let due = clock.schedule(now, 16000, false, Some((target, 1)));
            if i >= 6 {
                let delay = if i % 2 == 0 { 13 } else { 5 };
                assert_eq!(due, Some(now + D::from_millis(delay)));
            }
            clock.delivered(due.unwrap_or(now));
        }
    }

    #[test]
    fn native_upshift_requires_three_short_gaps() {
        let mut clock = FrameClock::default();
        let mut now = Instant::now();
        for (i, gap) in [16, 8, 8, 8, 8, 16].into_iter().enumerate() {
            now += D::from_millis(gap);
            let target = now + D::from_millis(16);
            let due = clock.schedule(now, 16000, false, Some((target, 1)));
            assert_eq!(due.is_none(), i == 3 || i == 4);
            clock.delivered(due.unwrap_or(now));
        }
    }

    #[test]
    fn sustained_upshift_survives_a_skipped_refresh() {
        let mut clock = FrameClock::default();
        let mut now = Instant::now();
        for (i, gap) in [16, 8, 8, 8, 16, 8, 16, 16].into_iter().enumerate() {
            now += D::from_millis(gap);
            let delay = clock.schedule(now, 16000, true, None);
            assert_eq!(delay.is_none(), (2..7).contains(&i));
            clock.delivered(now);
        }
    }

    #[test]
    fn early_refresh_releases_once_without_extending_an_armed_timer() {
        let mut clock = FrameClock::default();
        let now = Instant::now();
        let at = clock.schedule(now, 16000, true, None).unwrap();
        assert_eq!(
            clock.schedule(now + D::from_millis(1), 16000, true, None),
            Some(at)
        );
        assert_eq!(
            clock.schedule(now + D::from_millis(8), 16000, true, None),
            None
        );
        assert!(clock.deadline.is_none());
        assert_eq!(
            clock.schedule(now + D::from_millis(16), 16000, true, None),
            None
        );
    }

    #[test]
    fn long_forecast_requires_independent_refreshes_and_repetition() {
        for independent in [false, true] {
            let mut clock = FrameClock::default();
            let mut now = Instant::now();
            let mut delay = 0;
            for step in (0..=15).map(|i| if i % 4 == 0 { 64 } else { 16 }) {
                now += D::from_millis(step);
                delay = clock
                    .schedule(now, 16000, independent, None)
                    .unwrap()
                    .duration_since(now)
                    .as_millis();
                clock.delivered(now);
            }
            assert_eq!(delay, if independent { 61 } else { 13 });
            now += D::from_millis(16);
            assert!(
                clock.schedule(now, 16000, independent, None).unwrap()
                    <= now + D::from_millis(13)
            );
        }
    }

    #[test]
    fn only_an_isolated_half_period_relaxes_the_on_demand_reserve() {
        let t = Instant::now();
        let forecast = |gaps: [u64; 8], independent, target: Option<u64>| {
            let mut clock = FrameClock::default();
            let mut now = t;
            let mut result = None;
            for gap in std::iter::once(0).chain(gaps) {
                now += D::from_millis(gap);
                result = clock.schedule(
                    now,
                    16000,
                    independent,
                    target.map(|ms| (now + D::from_millis(ms), 1)),
                );
                clock.delivered(now);
            }
            result.unwrap() - now
        };
        let isolated = [16, 16, 8, 16, 16, 16, 16, 16];
        assert_eq!(forecast(isolated, false, None), D::from_millis(6));
        assert_eq!(forecast(isolated, true, None), D::from_millis(5));
        assert_eq!(forecast(isolated, false, Some(8)), D::from_millis(5));
        for other in [8, 15, 17, 24] {
            let mut noisy = isolated;
            noisy[4] = other;
            assert_eq!(forecast(noisy, false, None), D::from_millis(5));
        }
    }

    #[test]
    fn native_ticks_remove_dispatch_jitter_and_expose_skipped_refreshes() {
        let start = Instant::now();
        let ms = D::from_millis;
        let mut clock = FrameClock::default();
        for i in 0..=16 {
            let tick = start + ms(i * 16);
            let now = tick + ms(i % 4);
            let due = clock.schedule(now, 16000, false, Some((tick + ms(16), 1)));
            assert_eq!(due, Some(tick + ms(13)));
            clock.delivered(due.unwrap());
        }
        let tick = start + ms(17 * 16);
        clock.schedule(tick, 16000, false, Some((tick + ms(16), 2)));
        assert_eq!(clock.gaps[0], 8000);
        clock.delivered(tick);
        clock.schedule(tick + ms(16), 16000, false, Some((tick + ms(32), 3)));
        assert_eq!(clock.gaps[0], 16000);
    }

    #[test]
    fn missing_native_sample_breaks_the_timestamp_chain() {
        let start = Instant::now();
        let mut clock = FrameClock::default();
        let ms = D::from_millis;
        clock.schedule(start, 16000, false, Some((start + ms(16), 1)));
        clock.delivered(start);
        clock.schedule(start + ms(16), 16000, false, None);
        clock.delivered(start + ms(16));
        clock.schedule(start + ms(33), 16000, false, Some((start + ms(48), 2)));
        assert_eq!(clock.gaps[0], 17000);
    }

    #[test]
    fn one_slow_tick_does_not_imply_a_hidden_fast_tick() {
        let start = Instant::now();
        let ms = D::from_millis;
        for ticks in [0, 1, 2] {
            let mut clock = FrameClock::default();
            for i in 0..=9 {
                let now = start + ms(if i == 0 { 0 } else { 24 + 16 * (i - 1) });
                let count = if i == 1 { ticks } else { 1 };
                let due = clock.schedule(now, 16000, false, Some((now + ms(16), count)));
                let hidden = ticks != 1 && (1..=8).contains(&i);
                let delay = if hidden {
                    if i == 8 {
                        6
                    } else {
                        5
                    }
                } else {
                    13
                };
                assert_eq!(due, Some(now + ms(delay)), "ticks={ticks} gap={i}");
                clock.delivered(due.unwrap());
            }
        }
    }

    #[test]
    fn short_native_forecasts_only_recover_overlapping_delays() {
        let start = Instant::now();
        let ms = D::from_millis;
        let forecast = |dispatch: u64, slip, ticks| {
            let mut clock = FrameClock::default();
            let at = clock
                .schedule(start, 16000, false, Some((start + ms(16), 1)))
                .unwrap();
            clock.timer_fired(at + ms(slip));
            clock.delivered(at + ms(slip));
            let now = start + ms(24 + dispatch);
            let due = clock.schedule(now, 16000, false, Some((start + ms(40), ticks)));
            due.map(|at| at - now)
        };
        // A 24 ms gap suggests an unseen 8 ms tick before a 16 ms tick.
        assert_eq!(forecast(3, 0, 2), Some(ms(5)));
        assert_eq!(forecast(2, 1, 2), Some(ms(4)));
        assert_eq!(forecast(3, 1, 2), Some(ms(3)));
        assert_eq!(forecast(4, 1, 2), Some(ms(3)));
        assert_eq!(forecast(3, 1, 1), Some(ms(9)));
    }

    #[test]
    fn native_target_only_advances_deadlines() {
        let now = Instant::now();
        for (target, delay) in [(0, None), (10, Some(7)), (33, Some(13))] {
            let mut clock = FrameClock::default();
            assert_eq!(
                clock.schedule(
                    now,
                    16000,
                    false,
                    Some((now + D::from_millis(target), 1))
                ),
                delay.map(|ms| now + D::from_millis(ms))
            );
        }
    }

    #[test]
    fn late_timer_and_recurring_work_increase_reserve() {
        let mut clock = FrameClock::default();
        let now = Instant::now();
        let at = clock.schedule(now, 16000, true, None).unwrap();
        clock.timer_fired(at + D::from_millis(2));
        assert_eq!(clock.reserve(), 5000);
        for cost in [6, 1, 6, 1] {
            clock.delivered(now);
            clock.requested(now + D::from_millis(cost));
        }
        assert_eq!(clock.reserve(), 10000);
        for _ in 0..8 {
            clock.delivered(now);
            clock.requested(now + D::from_millis(1));
        }
        assert_eq!(clock.reserve(), 5000);
    }
}
