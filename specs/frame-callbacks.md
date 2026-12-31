# Terminal frame callbacks

Experimental draft for independent terminal and TUI implementations. OSC
8635 takes its decimal number from U+21BB (↻, clockwise open circle arrow).
The number is provisional and carries no allocation or exclusivity claim.
Check for collisions and agree on a number with other implementers before
shipping. A client can use the protocol with or without synchronized output.

## Contract

A callback invites an application to produce its next update. It means the
terminal reached a render opportunity after accepting the request. Rio
issues it when the frontend consumes a snapshot, before GPU submission.
Presentation, visibility, refresh rate and time of scanout remain unknown.
There is no required display clock or promise of a particular frame rate.

Use 7-bit OSC (ESC ]) and ST (ESC backslash). Send ASCII fields exactly as
shown. Rio also accepts BEL as a terminator. Replies always use ST.

| Direction | OSC body | Effect |
| --- | --- | --- |
| App → terminal | `8635;frame;?` | Probe without requesting a frame |
| Terminal → app | `8635;frame;v1` | One-shot callbacks supported |
| App → terminal | `8635;frame;request;42` | Schedule the next callback |
| Terminal → app | `8635;frame;ready;42` | Consume request 42 once |
| App → terminal | `8635;frame;cancel` | Forget any pending request |

IDs are unsigned decimal 1 through 4294967295, with no signs, whitespace
or leading zeros. Ignore malformed messages, unknown verbs and echoed
replies. Reply text contains only a validated number and fixed tokens.
There is one pending ID per terminal stream. A later request replaces
the old one. Cancellation cannot recall bytes already sent. Clients must
match IDs and ignore stale replies. Drop pending work on RIS, alternate
screen transitions or disconnect. A support probe never arms a callback.

The host must arrange a render opportunity even when no cells changed.
While DEC mode 2026 is set, hold callbacks until a snapshot is allowed.
Continue processing probes and input. Never wait for a callback inside
an open synchronized update. Applications can combine a complete frame
and request in one write.

```text
ESC [ ? 2026 h
... ordinary incremental terminal updates ...
ESC ] 8635 ; frame ; request ; 42 ESC \
ESC [ ? 2026 l
```

Spaces above separate tokens on paper. No padding is transmitted.

## Client policy

Probe in raw mode with an input parser that can handle fragmented replies
mixed with keys and paste. Fall back to normal drawing after a bounded
wait. A callback can be delayed indefinitely in a hidden pane. Do not block
editing or process shutdown on it. Cancel before restoring cooked input.
An app that loses feedback should retire the outstanding ID and resume
local timing. A replacement request can race an earlier reply.

* Handle input immediately. Send the first frame promptly. For scrolling,
  animations and background updates, accumulate model changes while waiting.
  On readiness, draw the newest model when dirty. If idle, stop requesting.
* Diff against the last state **sent**. Never drop already encoded deltas
  from an ordered stream. Flush a final dirty state when motion stops.
* For direct interaction, bypass the wait for urgent key echo. The next
  request replaces the old token. Avoid a round trip per keystroke on SSH.
* A multiplexer should answer for its own pane scheduling, keep distinct
  client IDs and suppress inactive panes. Blind forwarding risks collisions
  and wrong-pane replies. A recording should omit callback traffic on replay.

Rio's desktop frontend opts in. A Rust librio host opts in via
`SurfaceDelegate::handles_frame_callbacks` and drives `RenderState::update`
at its own cadence. A host updating after every write can only signal that
same cadence. VT-only hosts leave support off unless they schedule work and
call `frame_ready` after snapshotting under the terminal lock.

## Why these choices

[Wayland frame callbacks](https://wayland.freedesktop.org/docs/html/apa.html#protocol-spec-wl_surface-request-frame)
and [requestAnimationFrame](https://developer.mozilla.org/en-US/docs/Web/API/Window/requestAnimationFrame)
provide precedents for one-shot pacing and reduced activity when hidden.
[Wayland presentation feedback](https://wayland.app/protocols/presentation-time)
separately handles presented and discarded content. Reporting those outcomes
would require tracking frames through the compositor.

[Android frame pacing](https://developer.android.com/games/sdk/frame-pacing)
describes the latency cost of filling a render queue. [DXGI's waitable swap
chain](https://learn.microsoft.com/en-us/windows/uwp/gaming/reduce-latency-with-dxgi-1-3-swap-chains)
places waiting before rendering. [Apple's display deadline](https://developer.apple.com/documentation/quartzcore/cametaldisplaylink/update/targettimestamp)
and [Chromium's scheduler](https://chromium.googlesource.com/chromium/src/+/refs/heads/main/cc/scheduler/scheduler.cc)
inspired testing later input sampling. [Research on asynchronous input and
output rates](https://gery.casiez.net/async/) motivates varying the cadence.
That paper studies spatial jitter. It does not validate our editor heuristic.

## Reproducing the benchmark

```sh
cargo run --release -p librio --no-default-features --example frame_pacing -- --paced
```

[The harness](../librio/examples/frame_pacing.rs) drives the real VT parser,
mode 2026, snapshot and reply paths in process. It simulates 1,024 refresh
opportunities on a 120 × 40 grid, changing either one or 40 styled rows
per update. It checks the sampled cell and each expected callback, including
the final model flush. Median elapsed work per opportunity across nine timed
runs after one warm-up, on arm64 macOS in release mode. Includes producer
formatting and reply verification. Excludes real PTY transport, GPU work,
display waits and SSH. Times are indicative, especially sub-microsecond runs.

* **Eager** sends every change. Before used base e32b0f89cd with the eager
  benchmark driver. After includes the protocol implementation.
* **Oracle** knows the refresh schedule exactly and draws at the last tick.
  This control shows how much an application with a reliable clock can save.
* **Callback** draws on the first input tick after receiving permission.
* **Late** estimates the next interval from the shortest of four recent
  reply intervals and leaves one input tick of slack. Only the harness
  implements this heuristic. It needs no timing data on the wire.

| Rows | Changes per poll | Before eager | After eager | Oracle | Callback | Late |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 619 ns | 640 ns | 657 ns | 781 ns | 1,026 ns |
| 1 | 4 | 1,802 ns | 2,175 ns | 637 ns | 761 ns | 773 ns |
| 1 | 8 | 3,317 ns | 3,216 ns | 620 ns | 767 ns | 777 ns |
| 40 | 1 | 17,153 ns | 17,075 ns | 17,956 ns | 17,694 ns | 17,155 ns |
| 40 | 4 | 52,000 ns | 52,073 ns | 16,965 ns | 17,146 ns | 17,596 ns |
| 40 | 8 | 98,531 ns | 98,892 ns | 17,035 ns | 17,211 ns | 17,230 ns |

The timing table above predates the switch to OSC 8635. The shorter
identifier saves one byte per request and one per reply. With OSC 8635,
at eight full redraws per opportunity, eager sent 46,217,728 bytes. Late
sent 5,810,336 bytes and received 24,493 bytes, including a final redraw.
The gain comes from coalescing producer work. A well-paced client may see
only overhead. The oracle needed no callback traffic.

| Input changes per opportunity | Mean age in input ticks, callback | Mean age, late |
| --- | ---: | ---: |
| 1 | 0 | 0 |
| 4 | 3 | 1.01 |
| 8 | 7 | 1.03 |
| Repeating 8, 4, 12, 8 (printed as 0x) | 7 | 5.01 |

Age is the difference between latest input and the model in the snapshot.
Eager and oracle have zero simulated age. Synthetic input ticks carry no
wall-clock duration. None of these schedules missed a poll. A sudden speedup
or variable transport delay can defeat the estimate. Measure real PTY
round trips, hidden-tab wakeups, dropped refreshes and input-to-photon
latency before relying on prediction. Boo, remote hosts and multiplexers
were not benchmarked.
