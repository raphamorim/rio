//! Synthetic coding-agent workload. No external process, PTY or GPU.
//! cargo run --release -p librio --no-default-features --example frame_stress
use librio::{Engine, RenderState, SurfaceDelegate, SurfaceDesc, SurfaceId};
use std::fmt::Write;
use std::sync::{
    atomic::{AtomicUsize, Ordering::Relaxed},
    Arc, Mutex,
};
use std::time::Instant;

#[derive(Default)]
struct Host {
    wakes: AtomicUsize,
    replies: AtomicUsize,
    last: Mutex<Vec<u8>>,
}
impl SurfaceDelegate for Host {
    fn handles_frame_callbacks(&self) -> bool {
        true
    }
    fn wakeup(&self, _: SurfaceId) {
        self.wakes.fetch_add(1, Relaxed);
    }
    fn output(&self, _: SurfaceId, bytes: &[u8]) {
        self.replies.fetch_add(1, Relaxed);
        let mut last = self.last.lock().unwrap();
        last.clear();
        last.extend_from_slice(bytes);
    }
}

const ROWS: usize = 60;
const COLS: usize = 180;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Policy {
    Eager,
    RequestEveryDraw,
    Paced,
}

fn draw(out: &mut String, seq: usize, policy: Policy) {
    out.clear();
    out.push_str("\x1b[?2026h\x1b[?25l");
    // Rolling transcript, colored diff, command status, editable prompt.
    for row in 1..ROWS - 1 {
        let n = seq + row;
        let (color, sign) = [(32, '+'), (31, '-'), (36, '>'), (37, ' ')][n % 4];
        write!(out,"\x1b[{row};1H\x1b[2K\x1b[{color}m{sign} src/renderer.rs:{n:06}\x1b[0m  let snapshot = render(&state, {seq}); // {:100}",n%1000).unwrap();
    }
    write!(out,"\x1b[59;1H\x1b[2K\x1b[1m{} Running tests · {seq} events\x1b[0m\x1b[60;1H\x1b[2K> review changes",['⠋','⠙','⠹','⠸'][seq%4]).unwrap();
    if policy != Policy::Eager {
        write!(out, "\x1b]8635;frame;request;{seq}\x1b\\").unwrap();
    }
    out.push_str("\x1b[?25h\x1b[?2026l");
}

#[derive(Default, Debug)]
struct Stats {
    frames: usize,
    bytes: usize,
    wakes: usize,
    replies: usize,
    age: usize,
    max_age: usize,
    elapsed_us: u128,
    p99_us: u128,
}

fn run(policy: Policy, bursts: &[usize]) -> (Stats, String) {
    let host = Arc::new(Host::default());
    let engine = Engine::new(host.clone());
    let surface = engine
        .create_surface(&SurfaceDesc {
            cols: COLS as _,
            rows: ROWS as _,
            ..Default::default()
        })
        .unwrap();
    let mut state = RenderState::new(&surface);
    state.update();
    host.wakes.store(0, Relaxed);
    let mut stats = Stats::default();
    let mut out = String::with_capacity(16384);
    let mut samples = Vec::with_capacity(bursts.len());
    let (mut seq, mut sent) = (0, 0);
    let mut waiting = false;
    let start = Instant::now();
    for &burst in bursts {
        let before = Instant::now();
        for _ in 0..burst {
            seq += 1;
            if waiting && policy == Policy::Paced {
                continue;
            }
            sent = seq;
            draw(&mut out, sent, policy);
            stats.bytes += out.len();
            stats.frames += 1;
            surface.inject_output(out.as_bytes());
            waiting = policy != Policy::Eager;
        }
        state.update();
        if waiting {
            let expected = format!("\x1b]8635;frame;ready;{sent}\x1b\\");
            assert_eq!(host.last.lock().unwrap().as_slice(), expected.as_bytes());
            waiting = false;
        }
        stats.age += seq - sent;
        stats.max_age = stats.max_age.max(seq - sent);
        samples.push(before.elapsed().as_micros());
    }
    // Drain the final dirty model even when no further events arrive.
    if sent != seq {
        draw(&mut out, seq, policy);
        stats.bytes += out.len();
        stats.frames += 1;
        surface.inject_output(out.as_bytes());
        state.update();
        assert_eq!(
            *host.last.lock().unwrap(),
            format!("\x1b]8635;frame;ready;{seq}\x1b\\").as_bytes()
        );
    }
    stats.elapsed_us = start.elapsed().as_micros();
    samples.sort_unstable();
    stats.p99_us = samples[(samples.len() * 99).div_ceil(100) - 1];
    stats.wakes = host.wakes.load(Relaxed);
    stats.replies = host.replies.load(Relaxed);
    let mut text = String::new();
    for row in 0..ROWS {
        for col in 0..COLS {
            text.push(state.square(row, col).unwrap().c());
        }
    }
    assert!(text.contains(&format!("Running tests · {seq} events")));
    (stats, text)
}

// Bounded, in-process control traffic while the host delays its next pull.
fn controls(count: usize, query: bool) -> (usize, usize, u128) {
    let host = Arc::new(Host::default());
    let engine = Engine::new(host.clone());
    let surface = engine.create_surface(&SurfaceDesc::default()).unwrap();
    let mut state = RenderState::new(&surface);
    state.update();
    host.wakes.store(0, Relaxed);
    let start = Instant::now();
    for _ in 0..count {
        surface.inject_output(if query {
            b"\x1b]8635;frame;?\x07"
        } else {
            b"\x1b]8635;frame;request;1\x07"
        });
    }
    state.update();
    (
        host.wakes.load(Relaxed),
        host.replies.load(Relaxed),
        start.elapsed().as_micros(),
    )
}

fn main() {
    for (name, pattern) in [
        ("steady", &[1][..]),
        ("burst", &[16]),
        ("stalls", &[2, 4, 8, 2, 4, 8, 4, 224]),
    ] {
        let bursts: Vec<_> = pattern.iter().copied().cycle().take(128).collect();
        let mut reference = None;
        for policy in [Policy::Eager, Policy::RequestEveryDraw, Policy::Paced] {
            let mut runs = Vec::new();
            for i in 0..6 {
                let (s, text) = run(policy, &bursts);
                assert_eq!(reference.get_or_insert_with(|| text.clone()), &text);
                if i != 0 {
                    runs.push(s);
                }
            }
            runs.sort_by_key(|s| s.elapsed_us);
            let s = &runs[2];
            println!(
                "{name} {policy:?} {s:?} mean_age={:.2} events",
                s.age as f64 / bursts.len() as f64
            );
        }
    }
    for query in [false, true] {
        let (wakes, replies, us) = controls(100_000, query);
        println!("100000 query={query} wakes={wakes} replies={replies} elapsed_us={us}");
    }
}

#[test]
fn burst_drains_and_coalesces() {
    let bursts = [2, 4, 64];
    let (base, text) = run(Policy::Eager, &bursts);
    assert_eq!(base.frames, 70);
    assert_eq!(base.replies, 0);
    for policy in [Policy::RequestEveryDraw, Policy::Paced] {
        let (s, actual) = run(policy, &bursts);
        assert_eq!(text, actual);
        let paced = policy == Policy::Paced;
        assert_eq!(s.frames, if paced { 4 } else { 70 });
        assert_eq!(s.replies, if paced { 4 } else { 3 });
        assert_eq!(s.wakes, s.replies);
        assert_eq!(s.max_age, if paced { 63 } else { 0 });
    }
    let (wakes, replies, _) = controls(1000, false);
    assert_eq!((wakes, replies), (1, 1));
}
