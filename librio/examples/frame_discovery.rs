//! cargo run --release -p librio --no-default-features --example frame_discovery
use librio::frame::{Discovery, Support, PROBE};
use librio::{Engine, SurfaceDelegate, SurfaceDesc, SurfaceId};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Default)]
struct Host {
    replies: Mutex<Vec<(SurfaceId, Vec<u8>)>>,
}
impl SurfaceDelegate for Host {
    fn wakeup(&self, _: SurfaceId) {}
    fn output(&self, id: SurfaceId, bytes: &[u8]) {
        self.replies.lock().unwrap().push((id, bytes.to_vec()));
    }
}

fn discovery() {
    // A delegate that ignores OSC 8635 still answers primary DA.
    let host = Arc::new(Host::default());
    let engine = Engine::new(host.clone());
    let surface = engine.create_surface(&SurfaceDesc::default()).unwrap();
    let start = Instant::now();
    for _ in 0..10_000 {
        surface.inject_output(PROBE);
        let mut replies = host.replies.lock().unwrap();
        assert_eq!(replies.len(), 1);
        let (_, da) = replies.pop().unwrap();
        assert_eq!(
            Discovery::default().primary_da(da.strip_prefix(b"\x1b[").unwrap()),
            Some(Support::Unsupported)
        );
    }
    println!(
        "unsupported DA1 discovery: {} ns/probe, 10000 early exits",
        start.elapsed().as_nanos() / 10000
    );
}

fn main() {
    assert!(!cfg!(feature = "pty"), "use --no-default-features");
    discovery();
}

#[cfg(not(feature = "pty"))]
#[test]
fn unsupported_probe_finishes_on_da() {
    discovery();
}
