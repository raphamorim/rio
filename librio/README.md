# librio

Embeddable terminal core extracted from [Rio](https://github.com/raphamorim/rio):
PTY spawning, VT parsing, terminal state, and a host-pulled render-state API
with per-row dirty tracking. No drawing or windowing code — bring your own
renderer.

`librio` wraps [`rio-vt`](../rio-vt) as a C ABI for non-Rust consumers (Swift,
C, and anything that speaks C). It is **not published to crates.io**: it lives
in the Rio source tree and ships as the `RioKit.xcframework` static library in
Rio's GitHub releases. If you write Rust, depend on `rio-vt` directly.

The Rust surface it exposes over the C boundary:

```rust
use librio::{Engine, RenderState, SurfaceDelegate, SurfaceDesc};
use std::sync::Arc;

struct Delegate;
impl SurfaceDelegate for Delegate {
    fn wakeup(&self, _surface: usize) { /* schedule a render */ }
}

let engine = Engine::new(Arc::new(Delegate));
let surface = engine.create_surface(&SurfaceDesc::default())?;
let mut state = RenderState::new(&surface);
surface.text("ls\r");
state.update();
```

The C ABI is compiled by default (`crate-type = ["staticlib"]`); see
`librio/include` for the curated header and modulemap, and the `Makefile`
`librio-xcframework` target for packaging.

### Without a PTY

A host that carries the bytes itself (a WebSocket, an SSH channel, a
test harness) builds without the `pty` feature:

```sh
cargo build -p librio --no-default-features                      # no PTY, no image decode
cargo build -p librio --no-default-features --features graphics  # no PTY, with images
```

Program output goes in with `rio_surface_inject_output`, and the bytes for the
program (keys, text, mouse reports, query replies) come out through the
`output_cb` field of `rio_runtime_config_s`. On macOS this build links with
only `-liconv -lc++` (no frameworks); `make librio-ctest-host` builds and runs
`librio/ctest/host.c`, the C gate for it. Features: `pty`, `graphics` and
`nerd-font` (the embedded symbols font), all on by default; `rio_features()`
reports which ones a library was built with. See
[specs/librio.md](../specs/librio.md) for the host-transport contract.
