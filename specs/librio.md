# librio

`librio` is an embeddable terminal library extracted from Rio: the PTY and VT
state core, usable from Swift, C, and anything that speaks C, without pulling in
a windowing stack.

It began as a research exercise studying two prior art decompositions, the
libghostty split (a terminal-state library shipped first, renderer as a later
peer) and [libvterm](https://www.leonerd.org.uk/code/libvterm/), then kept the
parts that fit Rio's existing engine and dropped the rest.

`librio` is a single Rust crate that wraps [`rio-vt`](../rio-vt), Rio's terminal
core, and compiles to a C ABI. It is deliberately VT-only: PTY, VT state, and a
host-pulled render-state API, with no renderer.

## Distribution

`librio` is **not published to crates.io**. It lives in the Rio source tree and
exists only to produce static artifacts: a `RioKit.xcframework` (static lib +
curated header + `module.modulemap`, `module RioKit`) shipped in Rio's GitHub
releases, built with `cargo build` then `lipo` and
`xcodebuild -create-xcframework`. The C header is curated (cbindgen seeds it,
never auto-committed).

If you write Rust, depend on `rio-vt` directly; that is the published, idiomatic
crate. `librio` is the C boundary for everyone else, and versions with Rio.

## Design

Owns the PTY (`teletypewriter`), the VT machine (`Machine` / `performer`), and
the grid (`Crosswords`). Knows nothing about pixels: the host pulls a
render-state snapshot with per-row dirty flags (which the host resets) and
draws it however it likes. This pull model is the permanent dogfood test: if
our own renderer can be built on it, so can a third-party CPU renderer, a wasm
canvas, a TUI proxy, or a test harness.

The callback surface is deliberately small: `userdata` + a `wakeup_cb` + a
single enum-tagged `action_cb` + clipboard, close-surface and program-status
callbacks. Adding a new action never changes the ABI struct. Program status
(OSC 7501) is the one payload too rich for `rio_action_s` (four strings plus
typed fields), so it has its own `program_status_cb`, appended at the end of
the config struct: a zero-initialized config leaves it NULL and ignores
OSC 7501. Input is a per-surface set of entry
points: key (returns a consumed bool), text, preedit (IME), mouse
button/pos/scroll, set_size, set_content_scale, set_focus, set_occlusion.

### Rust API

```rust
pub struct Engine { /* shared config, action fan-out */ }
pub struct Surface { /* one PTY + grid; owns the IO threads */ }
pub struct RenderState { /* snapshot + dirty rows */ }

pub trait SurfaceDelegate: Send + Sync {
    fn wakeup(&self);                                  // any thread; schedule only
    fn action(&self, surface_id: SurfaceId, action: Action);
    fn clipboard_write(&self, kind: ClipboardKind, text: &str);
    fn close_surface(&self, surface_id: SurfaceId);
}

pub enum Action {
    SetTitle(String),
    RingBell,
    ChildExited(i32),
    CursorShape(CursorShape),
    // grows freely
}

impl Surface {
    pub fn new(engine: &Engine, desc: SurfaceDesc) -> Result<Surface>;
    pub fn key(&self, event: KeyEvent) -> bool;        // true = consumed
    pub fn text(&self, s: &str);
    pub fn preedit(&self, s: &str);
    pub fn mouse_button(&self, ...); pub fn mouse_pos(&self, ...);
    pub fn scroll(&self, dx: f64, dy: f64);
    pub fn set_size(&self, cols: u16, rows: u16, px_w: u32, px_h: u32);
    pub fn set_content_scale(&self, scale: f64);
    pub fn set_focus(&self, focused: bool);
    pub fn set_occlusion(&self, occluded: bool);
}

impl RenderState {
    pub fn new(surface: &Surface) -> RenderState;
    pub fn update(&mut self);                          // snapshot under the terminal lock
    pub fn dims(&self) -> (u16, u16);
    pub fn row_dirty(&self, row: u16) -> bool;
    pub fn reset_dirty(&mut self);
    pub fn cell(&self, row: u16, col: u16) -> Cell;    // materialized view
    pub fn row_cells(&self, row: u16) -> &[Cell];
    pub fn cursor(&self) -> Cursor;
    pub fn selection(&self) -> Option<SelectionRange>;
    pub fn palette(&self) -> &Palette;
}
```

### C ABI

```c
typedef struct rio_engine        rio_engine_t;
typedef struct rio_config        rio_config_t;
typedef struct rio_surface       rio_surface_t;
typedef struct rio_render_state  rio_render_state_t;

typedef enum {
  RIO_ACTION_SET_TITLE, RIO_ACTION_RING_BELL,
  RIO_ACTION_CHILD_EXITED, RIO_ACTION_CURSOR_SHAPE,
} rio_action_tag_t;
typedef struct { rio_action_tag_t tag; /* tagged union payload */ } rio_action_s;

typedef struct {
  void *userdata;
  void (*wakeup_cb)(void *ud);                    /* any thread; schedule only */
  void (*action_cb)(void *ud, rio_surface_t*, rio_action_s);
  void (*clipboard_write_cb)(void *ud, int kind, const char *utf8);
  void (*close_surface_cb)(void *ud, rio_surface_t*);
  void (*program_status_cb)(void *ud, rio_surface_t*,
                            const rio_program_status_s*); /* OSC 7501 */
} rio_runtime_config_s;

rio_engine_t  *rio_engine_new(const rio_runtime_config_s*, const rio_config_t*);
void           rio_engine_free(rio_engine_t*);

rio_surface_t *rio_surface_new(rio_engine_t*, const rio_surface_config_s*);
void           rio_surface_free(rio_surface_t*);
bool rio_surface_key(rio_surface_t*, rio_key_event_s);   /* true = consumed */
void rio_surface_text(rio_surface_t*, const char*, uintptr_t);
void rio_surface_preedit(rio_surface_t*, const char*, uintptr_t);
void rio_surface_mouse_button(rio_surface_t*, rio_mouse_event_s);
void rio_surface_mouse_pos(rio_surface_t*, double x, double y);
void rio_surface_scroll(rio_surface_t*, double dx, double dy);
void rio_surface_set_size(rio_surface_t*, uint16_t cols, uint16_t rows,
                          uint32_t px_w, uint32_t px_h);
void rio_surface_set_content_scale(rio_surface_t*, double);
void rio_surface_set_focus(rio_surface_t*, bool);
void rio_surface_set_occlusion(rio_surface_t*, bool);
void rio_surface_set_cursor_shaping_break(rio_surface_t*, bool); /* host splits runs at the cursor; default true */

rio_render_state_t *rio_render_state_new(rio_surface_t*);
void rio_render_state_free(rio_render_state_t*);
void rio_render_state_update(rio_render_state_t*);
bool rio_render_state_row_dirty(const rio_render_state_t*, uint16_t row);
void rio_render_state_reset_dirty(rio_render_state_t*);
void rio_render_state_dims(const rio_render_state_t*, uint16_t *cols, uint16_t *rows);
const rio_cell_s *rio_render_state_row(const rio_render_state_t*, uint16_t row,
                                       uintptr_t *out_len);
rio_cursor_s rio_render_state_cursor(const rio_render_state_t*);
```

Every `extern "C"` entry point wraps its body in `catch_unwind`, a Rust panic
must never unwind into Swift/C (UB).

Threading contract (identical to today's rioterm split): the surface owns the
PTY IO threads, a reader and a writer; `wakeup_cb`/`action_cb` may fire on the
reader and must only
flag/schedule. All `render_state_*` calls and input calls are host-thread safe
(input posts to the IO channel; render-state update takes the terminal lock,
which the reader yields to between chunks).

Use one render state per surface. `rio_render_state_update` consumes the
surface's dirty rows, so a second render state on the same surface can miss
row updates.

### Host transport (no PTY)

Built without the `pty` feature (`--no-default-features`, optionally with
`graphics`), librio spawns nothing and the host carries the bytes: to a
WebSocket, an SSH channel, a pipe, a test harness. `rio_surface_new` ignores
`shell`, `args` and `working_dir`; `rio_surface_child_pid` is 0,
`rio_surface_hangup_child` false and `rio_surface_foreground_process_name`
NULL. `rio_features()` tells a host which build it linked (`RIO_FEATURE_PTY`,
`RIO_FEATURE_GRAPHICS`, `RIO_FEATURE_NERD_FONT`), and `rio_abi_version()` which
ABI.

- Program output goes in through `rio_surface_inject_output`. The parser keeps
  its state between calls, so a chunk may end in the middle of a sequence.
- Everything the terminal sends to the program (key encodings, pasted and typed
  text, mouse reports, replies to queries such as DSR) comes out through
  `output_cb`, synchronously inside the call that produced it and in order,
  possibly with the terminal locked: copy the bytes and return.
- Nothing pumps the terminal on its own. When a synchronized update
  (mode 2026) holds the frame, `rio_surface_sync_remaining_ms` says when it
  expires; run one `rio_render_state_update` then, so a program that never
  ends the update still gets its frame shown.

```c
static void on_output(void *ud, rio_surface_id_t id, const uint8_t *bytes,
                      size_t len) {
  queue_for_program(ud, bytes, len);         /* copy and return */
}

rio_runtime_config_s config = {0};
config.wakeup_cb = on_wakeup;                /* schedule a render */
config.output_cb = on_output;
rio_engine_t *engine = rio_engine_new(&config);
rio_surface_t *surface = rio_surface_new(engine, &surface_config);
rio_render_state_t *state = rio_render_state_new(surface);

/* Bytes from the program: */
rio_surface_inject_output(surface, chunk, chunk_len);

/* On each render: */
rio_render_state_update(state);
rio_row_cell_s row[256];
for (uint16_t line = 0; line < rio_render_state_lines(state); line++) {
  if (!rio_render_state_row_dirty(state, line)) continue;
  size_t n = rio_render_state_row_cells(state, line, row, 256);
  draw_row(line, row, n < 256 ? n : 256); /* skip RIO_CELL_WIDTH_SPACER */
}
rio_render_state_reset_dirty(state);
int64_t ms = rio_surface_sync_remaining_ms(surface);
if (ms >= 0) schedule_render_in(ms);
```

`rio_render_state_row_cells` copies a whole row in one call, with each cell's
width (`RIO_CELL_WIDTH_*`: narrow, wide, its spacer, and the leading spacer a
wide char leaves at the end of a row it wrapped from) and flags (soft wrap,
cluster, underline color, OSC 8 link). `rio_surface_search` (regex over
scrollback + screen), `rio_surface_serialize` (a VT stream that rebuilds the
buffer), `rio_surface_history_size` and `rio_render_state_link_at` cover what a
host needs for find, save/restore and links. When a call fails,
`rio_last_error` gives the reason on the calling thread.

The embedded symbols-only Nerd Font is the `nerd-font` feature, on by default;
without it `rio_symbols_nerd_font` gives NULL and a zero length.
