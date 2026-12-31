//! Headless editor workload. Run with --release --no-default-features.
//! One model change per input tick. The last tick of each group is a
//! simulated display opportunity. Nothing sleeps or reads the wall clock
//! to decide when to draw.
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
    const PROBE_INTERVAL: usize = 16;

    fn observe(&mut self, now: usize) {
        if let Some(last) = self.previous.replace(now) {
            self.intervals[self.samples % self.intervals.len()] = now - last;
            self.samples += 1;
            let interval = *self.intervals.iter().min().unwrap();
            self.due = if self.samples.is_multiple_of(Self::PROBE_INTERVAL) {
                now + 1
            } else {
                now + interval.saturating_sub(1)
            };
        }
    }
}

const POLLS: usize = 1024;

#[derive(Clone, Copy)]
enum Cadence {
    Fixed(usize),
    Jitter,
    Faster,
}

impl Cadence {
    fn interval(self, poll: usize) -> usize {
        match self {
            Self::Fixed(n) => n,
            Self::Jitter => [8, 4, 12, 8][poll % 4],
            Self::Faster if poll < POLLS / 2 => 8,
            Self::Faster => 4,
        }
    }
}

fn run(rows: usize, cadence: Cadence, policy: &str) {
    let probe = matches!(policy, "callback" | "late");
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
        surface.inject_output(b"\x1b]8635;frame;?\x1b\\");
        assert_eq!(*host.0.lock().unwrap(), b"\x1b]8635;frame;v1\x1b\\");
        host.0.lock().unwrap().clear();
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
        let mut polls = 0;
        let mut next_poll = cadence.interval(0);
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
            }
            if poll {
                state.update();
                polls += 1;
                next_poll += cadence.interval(polls);
                if probe && !drain && ready {
                    missed += 1;
                }
                if probe && !drain && !ready {
                    if policy == "late" {
                        predictor.observe(tick);
                    }
                    let mut buf = host.0.lock().unwrap();
                    assert_eq!(
                        *buf,
                        format!("\x1b]8635;frame;ready;{frames}\x1b\\").as_bytes()
                    );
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
    };
    println!(
        "{rows:2} rows {rate:6} {policy:8} {} ns/poll frames={} tx={} rx={} age={:.2} ticks missed={}",
        times[4], counters.0, counters.1, counters.2, counters.3 as f64 / POLLS as f64, counters.4
    );
}

fn main() {
    assert!(!cfg!(feature = "pty"), "use --no-default-features");
    for rows in [1, 40] {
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
            }
        }
    }
}

#[test]
fn predictor_recovers_when_refresh_frequency_doubles() {
    // At most one probe interval should be lost regardless of the phase
    // of the refresh change relative to the probe.
    for phase in 0..Predictor::PROBE_INTERVAL {
        let mut predictor = Predictor::default();
        let mut missed = 0;
        let mut now = 0;
        for poll in 0..128 {
            now += if poll < 32 + phase { 8 } else { 4 };
            if now >= predictor.due {
                predictor.observe(now);
            } else {
                missed += 1;
                assert!(poll < 80, "failed to recover at phase {phase}");
            }
        }
        assert!(
            missed <= Predictor::PROBE_INTERVAL,
            "missed {missed} at phase {phase}"
        );
    }
}
