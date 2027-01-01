//! Wall-clock experiment. Run with --release --no-default-features.
//! Add -- --poll to use the PTY poll primitive instead of thread sleep.
//! The snapshot thread sleeps for 64 ms while a timer thread services
//! the same terminal. No PTY, GPU, busy waiting or synthetic clock.
use librio::{Engine, RenderState, SurfaceDelegate, SurfaceDesc, SurfaceId};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

struct Host(mpsc::Sender<Vec<u8>>);
impl SurfaceDelegate for Host {
    fn handles_frame_callbacks(&self) -> bool {
        true
    }
    fn wakeup(&self, _: SurfaceId) {}
    fn output(&self, _: SurfaceId, bytes: &[u8]) {
        self.0.send(bytes.to_vec()).unwrap();
    }
}

fn main() {
    assert!(!cfg!(feature = "pty"), "run with --no-default-features");
    let use_poll = std::env::args().any(|arg| arg == "--poll");
    let ms = Duration::from_millis;
    let mut slips = Vec::new();
    let mut ages = Vec::new();
    let mut counts = [0; 5];
    for _ in 0..100 {
        let (tx, rx) = mpsc::channel();
        let engine = Engine::new(Arc::new(Host(tx)));
        let surface = engine.create_surface(&SurfaceDesc::default()).unwrap();
        let mut ui = RenderState::new(&surface);
        // A second handle shares the terminal. Only the UI takes snapshots.
        let timer = RenderState::new(&surface);
        let submit = |id| {
            surface.inject_output(
                format!("\x1b[?2026h.\x1b]8635;frame;request;{id}\x07\x1b[?2026l")
                    .as_bytes(),
            );
        };
        submit(1);
        std::thread::scope(|scope| {
            let (arm, start) = mpsc::channel::<Instant>();
            let worker = scope.spawn(move || {
                let mut next = start.recv().ok();
                let mut samples = Vec::new();
                #[cfg(not(target_arch = "wasm32"))]
                let mut poll = use_poll.then(|| {
                    (
                        corcovado::Poll::new().unwrap(),
                        corcovado::Events::with_capacity(16),
                    )
                });
                while let Some(at) = next {
                    while let Some(wait) = at.checked_duration_since(Instant::now()) {
                        #[cfg(not(target_arch = "wasm32"))]
                        if let Some((poll, events)) = &mut poll {
                            poll.poll(events, Some(wait)).unwrap();
                            continue;
                        }
                        std::thread::sleep(wait);
                    }
                    let now = Instant::now();
                    samples.push(now.saturating_duration_since(at).as_micros());
                    next = timer.dispatch_event_frame_callback(now);
                }
                samples
            });
            let app = scope.spawn(move || {
                let mut submitted = Vec::new();
                for id in 1..=4 {
                    let Ok(bytes) = rx.recv_timeout(ms(90)) else {
                        break;
                    };
                    assert_eq!(
                        bytes,
                        format!("\x1b]8635;frame;ready;{id}\x1b\\").as_bytes()
                    );
                    submit(id + 1);
                    submitted.push(Instant::now());
                }
                submitted
            });
            let t = Instant::now();
            arm.send(ui.update_on_demand(t, 16000).unwrap()).unwrap();
            std::thread::sleep(ms(64));
            let end = Instant::now();
            slips.extend(worker.join().unwrap());
            let times = app.join().unwrap();
            let visible = times.partition_point(|at| *at <= end);
            counts[visible] += 1;
            ages.push((end - times[..visible].last().copied().unwrap_or(t)).as_micros());
        });
    }
    slips.sort_unstable();
    ages.sort_unstable();
    println!("Submissions during pause (0..4) {counts:?}");
    println!(
        "Wake slip us p50 {} p95 {} >=2ms {}/{}",
        slips[slips.len() / 2],
        slips[slips.len() * 95 / 100],
        slips.iter().filter(|v| **v >= 2000).count(),
        slips.len()
    );
    println!("Last submission age us p50 {} p95 {}", ages[50], ages[95]);
}
