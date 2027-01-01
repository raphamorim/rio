//! Headless editor workload. Run with --release --no-default-features.
//! One model change per input tick. The last tick of each group is a
//! simulated display opportunity. The sim-hint policy models the old client locally. Display
//! scheduling and transport delays use simulated ticks.
use librio::frame::{Discovery, Support, PROBE};
use librio::{Engine, RenderState, SurfaceDelegate, SurfaceDesc, SurfaceId};
use std::fmt::Write;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Default)]
struct Host(Mutex<Vec<u8>>);

impl SurfaceDelegate for Host {
    fn handles_frame_callbacks(&self) -> bool {
        true
    }
    fn wakeup(&self, _: SurfaceId) {}
    fn output(&self, _: SurfaceId, bytes: &[u8]) {
        self.0.lock().unwrap().extend_from_slice(bytes);
    }
}

// This client only knows when previous replies arrived. Estimate a
// conservative deadline from recent intervals, leaving one tick of slack.
// A faster display can look exactly like the old one if we keep missing
// every other refresh. Periodically request early to sample its true rate.
// No access to the simulator's display schedule or missed-poll counter.
#[derive(Default)]
struct Predictor {
    previous: Option<usize>,
    intervals: [usize; 4],
    samples: usize,
    due: usize,
}

impl Predictor {
    const PROBE_INTERVAL: usize = 8;

    fn observe(&mut self, now: usize) {
        if let Some(last) = self.previous.replace(now) {
            self.intervals[self.samples % self.intervals.len()] = now - last;
            self.samples += 1;
            let interval = *self.intervals.iter().min().unwrap();
            self.due = if self.samples.is_multiple_of(Self::PROBE_INTERVAL) {
                now + 1
            } else if self.samples.is_multiple_of(Self::PROBE_INTERVAL / 2) {
                // Sample a quadrupled refresh rate without paying the full
                // input age of an immediate request on every probe.
                now + (interval / 4).max(1)
            } else {
                now + interval.saturating_sub(1)
            };
        }
    }
}

// Estimate local preparation from completed writes only. Samples are in
// input ticks, rounded up. Keep the latest spike and a rolling p90 so
// isolated stalls age out. A separate reserve covers unobserved delay.
#[derive(Default)]
struct WorkBudget {
    costs: [usize; 16],
    samples: usize,
    local: usize,
    reserve: usize,
    since_increase: usize,
    late: u8, // One bit per recent reply.
}

impl WorkBudget {
    const RELEASE_AFTER: usize = 192;

    fn record(&mut self, ticks: usize) {
        self.costs[self.samples % self.costs.len()] = ticks;
        self.samples += 1;
        let mut sorted = self.costs;
        let used = self.samples.min(sorted.len());
        let rank = (9 * used).div_ceil(10) - 1;
        let (_, p90, _) = sorted[..used].select_nth_unstable(rank);
        self.local = ticks.max(*p90);
    }

    fn feedback(&mut self, elapsed: usize, expected: usize, reported: usize) {
        // Varying hints are useful evidence too. Allow small timing errors,
        // and require two large overruns within six replies before adding
        // slack. An isolated slow refresh should not make every draw early.
        let late = expected > 0
            && reported > 0
            && elapsed > reported + reported / 8
            && elapsed >= expected + expected / 2;
        self.late = if elapsed < reported {
            0
        } else {
            (self.late << 1) | u8::from(late)
        };
        if late && (self.late & 0b11_1111).count_ones() >= 2 {
            self.reserve = (self.reserve + 1).min(expected / 2);
            self.since_increase = 0;
            self.late = 0;
        } else if self.reserve > 0 {
            self.since_increase += 1;
            if self.since_increase >= Self::RELEASE_AFTER {
                self.reserve -= 1;
                self.since_increase = 0;
            }
        }
    }

    fn ticks(&self) -> usize {
        self.local.max(1).saturating_add(self.reserve)
    }
}

// A nominal monitor interval can stay fixed when the actual cadence
// changes. Replies alone can alias a faster cadence, so periodically
// send early even when observations and the hint appear to agree.
#[derive(Default)]
struct Timing {
    budget: WorkBudget,
    expected: usize,
    hints: [usize; 4],
    observed: [usize; 4],
    previous: Option<usize>,
    samples: usize,
    recent: [usize; Self::PROBE_INTERVAL],
}

impl Timing {
    const PROBE_INTERVAL: usize = 8;

    fn delay(&mut self, now: usize, us: usize) -> usize {
        let index = self.samples % self.hints.len();
        self.hints[index] = us / 1000;
        if let Some(last) = self.previous.replace(now) {
            self.observed[index] = now - last;
            self.budget.feedback(now - last, self.expected, us / 1000);
            self.expected = 0;
        }
        // A 12-tick gap ending in an 8-tick interval can hide a missed
        // 4-tick refresh. Keep that candidate for one probe cycle. Ignore
        // small residuals (noise) and whole multiples (stale rate hints).
        let gap = self.observed[index];
        let last_interval = us / 1000;
        let residual = gap.saturating_sub(last_interval);
        self.recent[self.samples % self.recent.len()] =
            if residual >= last_interval.div_ceil(2) && residual < last_interval {
                residual
            } else {
                gap
            };
        self.samples += 1;
        let hint = *self.hints.iter().min().unwrap();
        if hint == 0 || self.samples.is_multiple_of(Self::PROBE_INTERVAL) {
            return 1;
        }
        let shortest = *self.observed.iter().min().unwrap();
        // Trust a slower measured cadence only after four consistent
        // samples and a constant hint. On jitter, err toward earlier work.
        let interval = if self.observed.iter().all(|&v| v == shortest)
            && self.hints.iter().all(|&v| v == hint)
        {
            shortest
        } else {
            shortest.min(hint)
        };
        let interval = self
            .recent
            .iter()
            .copied()
            .filter(|&n| n != 0)
            .min()
            .unwrap_or(interval)
            .min(interval);
        self.expected = interval;
        interval.saturating_sub(self.budget.ticks()).max(1)
    }
}

const POLLS: usize = 1024;

#[derive(Clone, Copy)]
enum Cadence {
    Fixed(usize),
    Jitter,
    Faster,
    Stale,
    StaleJitter,
}

impl Cadence {
    fn interval(self, poll: usize) -> usize {
        match self {
            Self::Fixed(n) => n,
            Self::Jitter | Self::StaleJitter => [8, 4, 12, 8][poll % 4],
            Self::Faster | Self::Stale if poll < POLLS / 2 => 8,
            Self::Faster | Self::Stale => 4,
        }
    }
}

fn run(rows: usize, cadence: Cadence, policy: &str) {
    let probe = matches!(policy, "callback" | "late" | "sim-hint" | "rio");
    let host = Arc::new(Host::default());
    let engine = Engine::new(host.clone());
    let surface = engine
        .create_surface(&SurfaceDesc {
            cols: 120,
            rows: 40,
            ..Default::default()
        })
        .unwrap();
    let mut state = RenderState::new(&surface);
    state.update();
    if probe {
        surface.inject_output(PROBE);
        let mut d = Discovery::default();
        let mut buf = host.0.lock().unwrap();
        // This headless fixture only receives the two probe replies.
        let mut parts = std::str::from_utf8(&buf).unwrap().split("\x1b\\");
        assert!(d.osc(
            parts
                .next()
                .unwrap()
                .strip_prefix("\x1b]")
                .unwrap()
                .as_bytes()
        ));
        let da = parts.next().unwrap().strip_prefix("\x1b[").unwrap();
        assert_eq!(d.primary_da(da.as_bytes()), Some(Support::Basic));
        buf.clear();
    }
    let last = (0..POLLS).map(|p| cadence.interval(p)).sum::<usize>() - 1;
    let mut times = Vec::new();
    let mut out = String::new();
    let mut counters = (0, 0, 0, 0, 0);
    // A one-row sample can finish in under a millisecond. Give the
    // smallest cases enough warm-up before collecting the nine timings.
    let warmup = if rows == 1 { 64 } else { 1 };
    for sample in 0..warmup + 9 {
        let start = Instant::now();
        let mut bytes = 0;
        let mut replies = 0;
        let mut frames = 0;
        let mut ready = true;
        let mut drawn = 0;
        let mut age = 0;
        let mut missed = 0;
        let mut predictor = Predictor::default();
        let mut timing = Timing::default();
        let mut polls = 0;
        let mut next_poll = cadence.interval(0);
        let mut deadline = None;
        let epoch = start + std::time::Duration::from_secs(sample as u64 * 64);
        for input in 0..=last + 1 {
            // Flush the last model change if the producer stops between
            // callbacks. Include the drain in the work and wire counts.
            let drain = input > last;
            if drain && drawn == last {
                break;
            }
            let tick = input.min(last);
            let poll = drain || tick + 1 == next_poll;
            // An eager client draws every change. An oracle knows the exact
            // refresh schedule. The callback client only sees replies.
            if ready && (policy != "oracle" || poll) && (drain || tick >= predictor.due) {
                let preparation = (policy == "sim-hint" && !drain).then(Instant::now);
                drawn = tick;
                out.clear();
                out.push_str("\x1b[?2026h\x1b[?25l");
                for row in 1..=rows {
                    write!(
                        out,
                        "\x1b[{row};1H\x1b[38;5;{}m{:119}\x1b[0m",
                        tick % 256,
                        (b'A' + (tick % 26) as u8) as char
                    )
                    .unwrap();
                }
                frames += 1;
                if probe && !drain {
                    write!(out, "\x1b]8635;frame;request;{frames}\x1b\\").unwrap();
                    ready = false;
                }
                out.push_str("\x1b[?25h\x1b[?2026l");
                bytes += out.len();
                surface.inject_output(out.as_bytes());
                if let Some(started) = preparation {
                    // In-process, injection also includes parsing. On a
                    // PTY the observable boundary would be write completion.
                    timing.budget.record(started.elapsed().as_nanos().div_ceil(1_000_000) as usize);
                }
            }
            if poll {
                // One simulated input tick = 1,000 us. Report only the
                // interval that just elapsed, never the next interval.
                let interval = if matches!(cadence, Cadence::Stale | Cadence::StaleJitter)
                {
                    8 // Deliberately keep the old hint across the transition.
                } else {
                    cadence.interval(polls)
                };
                if policy == "rio" {
                    let at = epoch + std::time::Duration::from_millis(input as u64);
                    deadline = state.update_at(at, (interval * 1000) as u32);
                } else {
                    state.update();
                }
                polls += 1;
                next_poll += cadence.interval(polls);
                if probe && !drain && ready {
                    missed += 1;
                }
                if probe && !drain && !ready && deadline.is_none() {
                    if policy == "late" {
                        predictor.observe(tick);
                    }
                    let mut buf = host.0.lock().unwrap();
                    assert_eq!(
                        *buf,
                        format!("\x1b]8635;frame;ready;{frames}\x1b\\").as_bytes()
                    );
                    if policy == "sim-hint" {
                        // Historical client-side predictor, with an out-of-band
                        // simulated hint only. No timing data goes over OSC.
                        predictor.due = tick + timing.delay(tick, interval * 1000);
                    }
                    replies += buf.len();
                    buf.clear();
                    ready = true;
                }
                age += tick - drawn;
                assert_eq!(
                    state.square(rows - 1, 0).unwrap().c(),
                    (b'A' + (drawn % 26) as u8) as char
                );
                state.reset_dirty();
            }
            if let Some(at) = deadline {
                // A virtual one-shot host timer, independent of snapshots.
                // Deliver before the final flush even if input stops early.
                if input == last
                    || at <= epoch + std::time::Duration::from_millis(input as u64)
                {
                    state.dispatch_frame_callback(at);
                    let mut buf = host.0.lock().unwrap();
                    assert_eq!(
                        *buf,
                        format!("\x1b]8635;frame;ready;{frames}\x1b\\").as_bytes()
                    );
                    replies += buf.len();
                    buf.clear();
                    ready = true;
                    deadline = None;
                }
            }
        }
        assert_eq!(drawn, last);
        if sample >= warmup {
            times.push(start.elapsed().as_nanos() / POLLS as u128);
        }
        counters = (frames, bytes, replies, age, missed);
    }
    times.sort();
    let rate = match cadence {
        Cadence::Fixed(n) => format!("{n}x"),
        Cadence::Jitter => "jitter".into(),
        Cadence::Faster => "8x->4x".into(),
        Cadence::Stale => "stale".into(),
        Cadence::StaleJitter => "stale-jitter".into(),
    };
    println!(
        "{rows:2} rows {rate:6} {policy:8} {} ns/poll frames={} tx={} rx={} age={:.2} ticks missed={}",
        times[4], counters.0, counters.1, counters.2, counters.3 as f64 / POLLS as f64, counters.4
    );
}

// Separate deterministic stress trace. Only local cost is observable to
// the client. The harness delays arrival by both local and transport work.
fn cost_trace(local: usize, transport: usize, adaptive: bool) -> usize {
    let mut timing = Timing::default();
    let mut arrival = 0;
    let mut missed = 0;
    for poll in 1..=POLLS {
        let now = poll * 8;
        if arrival > now {
            missed += 1;
            continue;
        }
        timing.budget.record(local);
        let delay = timing.delay(now, 8000);
        let delay = if adaptive {
            delay
        } else if timing.expected == 0 {
            1
        } else {
            timing.expected.saturating_sub(1).max(1)
        };
        arrival = now + delay + local + transport;
    }
    missed
}

// One tick of observable preparation. Only the simulator knows when
// the next poll will occur and how long transport takes.
fn jitter_trace(steps: &[usize], nominal: bool, transport: usize) -> (usize, f64, usize) {
    let mut timing = Timing::default();
    let (mut now, mut arrival, mut pending, mut drawn) = (0, 0, 0, 0);
    let (mut missed, mut age, mut peak) = (0, 0, 0);
    for step in steps.iter().cycle().take(POLLS) {
        now += step;
        if arrival <= now {
            drawn = pending;
            timing.budget.record(1);
            let hint = if nominal { 8000 } else { step * 1000 };
            pending = now + timing.delay(now, hint);
            arrival = pending + 1 + transport;
            peak = peak.max(timing.budget.reserve);
        } else {
            missed += 1;
        }
        age += now - drawn;
    }
    (missed, age as f64 / POLLS as f64, peak)
}

const JITTER_TRACES: &[&[usize]] = &[
    &[8, 9],
    &[8, 8, 8, 9],
    &[8, 8, 8, 8, 4],
    &[8, 4, 12, 8],
    &[8, 8, 8, 8, 8, 8, 8, 8, 16],
];

fn main() {
    assert!(!cfg!(feature = "pty"), "use --no-default-features");
    if std::env::args().any(|a| a == "--costs") {
        for (local, transport) in [
            (0, 0),
            (1, 0),
            (2, 0),
            (3, 0),
            (4, 0),
            (1, 2),
            (2, 2),
            (0, 4),
        ] {
            println!(
                "local={local} transport={transport} fixed_misses={} adaptive_misses={}",
                cost_trace(local, transport, false),
                cost_trace(local, transport, true)
            );
        }
        for steps in JITTER_TRACES {
            for nominal in [false, true] {
                for transport in [0, 2] {
                    let (missed, age, peak) = jitter_trace(steps, nominal, transport);
                    println!("{steps:?} nominal={nominal} transport={transport} missed={missed} age={age:.2} peak_reserve={peak}");
                }
            }
        }
        return;
    }
    if std::env::args().any(|a| a == "--terminal") {
        for ms in [8, 16, 33] {
            for policy in ["callback", "rio"] {
                run(40, Cadence::Fixed(ms), policy);
            }
        }
        return;
    }
    for rows in [1, 40] {
        if std::env::args().any(|a| a == "--paced") {
            run(rows, Cadence::Stale, "sim-hint");
            run(rows, Cadence::StaleJitter, "sim-hint");
        }
        for rate in [
            Cadence::Fixed(1),
            Cadence::Fixed(4),
            Cadence::Fixed(8),
            Cadence::Jitter,
            Cadence::Faster,
        ] {
            run(rows, rate, "eager");
            run(rows, rate, "oracle");
            if std::env::args().any(|a| a == "--paced") {
                run(rows, rate, "callback");
                run(rows, rate, "late");
                run(rows, rate, "sim-hint");
            }
        }
    }
}

#[test]
fn predictor_recovers_across_refresh_changes() {
    for (interval, bound) in [(4, 3), (2, 9)] {
        for phase in 0..Predictor::PROBE_INTERVAL {
            let mut predictor = Predictor::default();
            let mut missed = 0;
            let mut now = 0;
            for poll in 0..128 {
                now += if poll < 32 + phase { 8 } else { interval };
                if now >= predictor.due {
                    predictor.observe(now);
                } else {
                    missed += 1;
                    assert!(poll < 64, "failed to recover at phase {phase}");
                }
            }
            assert!(missed <= bound, "missed {missed} at phase {phase}");
        }
    }
}

#[test]
fn timed_client_starts_early_and_handles_unknown_and_jitter() {
    let mut hints = Timing::default();
    for i in 1..=4 {
        assert_eq!(hints.delay(i * 8, 8000), 1);
    }
    assert_eq!(hints.delay(40, 8000), 7);
    assert_eq!(hints.delay(48, 0), 1);
    let mut now = 48;
    for _ in 0..64 {
        for us in [8000, 4000, 12000, 8000] {
            now += us / 1000;
            assert!(hints.delay(now, us) <= 3);
        }
    }
}

#[test]
fn stale_hint_recovers_at_every_probe_phase() {
    for step in [4, 2, 1] {
        for phase in 0..Timing::PROBE_INTERVAL {
            let mut timing = Timing::default();
            let (mut now, mut due, mut misses) = (0, 0, 0);
            let change = 512 + phase;
            for poll in 0..POLLS {
                now += if poll < change { 8 } else { step };
                if now >= due {
                    due = now + timing.delay(now, 8000);
                } else {
                    misses += 1;
                    assert!(poll >= change && poll < change + 64);
                }
            }
            assert!(misses <= (Timing::PROBE_INTERVAL - 1) * (8 / step - 1));
        }
    }
}

#[test]
fn short_stale_hint_yields_to_consistent_observations() {
    let mut timing = Timing::default();
    for i in 1..=4 {
        timing.delay(i * 8, 4000);
    }
    assert_eq!(timing.delay(40, 4000), 7);
}

#[test]
fn stale_hint_with_jitter_keeps_sampling_short_intervals() {
    for phase in 0..4 {
        let mut timing = Timing::default();
        let (mut now, mut due) = (0, 0);
        for poll in 0..POLLS {
            now += Cadence::Jitter.interval(poll + phase);
            assert!(now >= due, "miss at phase {phase}, poll {poll}");
            due = now + timing.delay(now, 8000);
        }
        assert_eq!(timing.budget.reserve, 0);
    }
}

#[test]
fn budget_covers_preparation_and_late_delivery() {
    for cost in 0..=4 {
        assert_eq!(cost_trace(cost, 0, true), 0);
    }
    for (local, transport) in [(1, 2), (2, 2), (0, 4)] {
        assert!(cost_trace(local, transport, true) < 32);
        assert!(cost_trace(local, transport, false) > 400);
    }
}

#[test]
fn budget_releases_old_spikes_and_delivery_reserve() {
    let mut budget = WorkBudget::default();
    budget.record(4);
    budget.feedback(16, 8, 8);
    assert_eq!(budget.reserve, 0);
    budget.feedback(16, 8, 8);
    assert_eq!(budget.ticks(), 5);
    for _ in 0..WorkBudget::RELEASE_AFTER {
        budget.record(1);
        budget.feedback(8, 8, 8);
    }
    assert_eq!(budget.ticks(), 1);
}

#[test]
fn budget_handles_jitter_with_and_without_transport_delay() {
    for trace in JITTER_TRACES {
        let mut steps = trace.to_vec();
        for phase in 0..steps.len() {
            for nominal in [false, true] {
                let (missed, age, peak) = jitter_trace(&steps, nominal, 0);
                // When the short interval comes first, there is no previous
                // reply from which to measure it during warm-up.
                assert!(
                    missed <= usize::from(phase != 0) && peak == 0,
                    "{steps:?} nominal={nominal}: {missed} misses, peak {peak}"
                );
                if steps.contains(&16) {
                    assert!(age < 3.0, "stall inflated age to {age}");
                }
                let (missed, _, peak) = jitter_trace(&steps, nominal, 2);
                assert!(
                    missed < 32 && peak <= 4,
                    "{steps:?} nominal={nominal}: {missed} misses, peak {peak}"
                );
            }
            steps.rotate_left(1);
        }
    }
}
