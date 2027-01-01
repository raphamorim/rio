# Terminal frame callbacks

Experimental draft for independent terminal and TUI implementations. OSC
8635 takes its decimal number from U+21BB (↻, clockwise open circle arrow).
The number is provisional and carries no allocation or exclusivity claim.
Check for collisions and agree on a number with other implementers before
shipping. A client can use the protocol with or without synchronized output.

## Contract

A callback invites an application to prepare its next update shortly before
an anticipated rendering opportunity. **The terminal owns the prediction.**
The client can draw as soon as it receives a matching reply. No client
clock, refresh estimate, timestamp or scheduling algorithm is required.

The terminal should leave enough time for the application to prepare and
transmit the update. If cadence is unknown or the budget is tight, it can
reply at the current rendering opportunity. Delivery is best effort.
A callback guarantees neither visibility nor GPU submission, and carries
no promise about the next presentation time.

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
replies. Reply text contains only validated numbers and fixed tokens.
There is one pending ID per terminal stream. A later request replaces
the old one. Cancellation cannot recall bytes already sent. Clients must
match IDs and ignore stale replies. Drop pending work on RIS, alternate
screen transitions or disconnect. A support probe never arms a callback.

The host must arrange a render opportunity even when no cells changed.
Coalesce replacement requests into the same scheduled wakeup. Check for
new damage under the terminal lock before taking the idle path. A UI
overlay, animation or another pane can still require presentation.
Never answer immediately in the parser, which can create a busy loop.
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

## Discovery

Send the support query followed by primary device attributes (`CSI c`) in
one write. [Discovery](../librio/src/frame.rs) takes decoded OSC and CSI
bodies. On ordered transports a primary DA reply without a preceding
positive answer ends the probe early. If answers can be reordered, wait
for support or a bounded timeout. Route DA to other interested handlers.
Ignore late answers once the negotiation ends. Support is explicit and
never inferred from DA alone.

## Scheduling in Rio

The following numbers are local policy. Independent implementations can
choose different estimates without changing the messages.

1. Keep up to 24 gaps per requesting stream. Default to the shorter of the
   nominal monitor period and the last eight gaps. Only trust a nonuniform
   cycle of two to eight intervals after three repetitions agree within
   750 µs at matching positions. Discard history after 100 ms of inactivity
   or a nominal period change larger than 1 ms.
2. Reserve 2 ms of slack plus at least 1 ms for preparation. Track the
   time between a reply and a follow-up request. Use the larger of the
   newest cost and the second largest of eight samples. Costs above 12 ms
   count as idle. Recent timer lateness adds up to 4 ms of extra slack,
   decaying by a quarter after each punctual timer. On demand, if seven
   of eight gaps match the nominal interval and the remaining gap implies
   a half interval (within 750 µs), allow 1 ms more time for new input.
   This adjustment applies only without a repeating forecast and before
   the native target cap. It preserves the measured cost and jitter reserve.
   For forecasts of 10 ms or less with a valid native tick count, if UI
   dispatch has consumed more than 2 ms, advance the callback by the
   excess capped at the recent timer lateness estimate. This additional
   correction is zero when timers have been punctual.
3. Arm one timer before the forecast opportunity. Reply at the snapshot
   for unknown cadence, a nominal period outside 3–40 ms, a period of
   10 ms or less, a sustained shift to a fast rate or under 1 ms of
   remaining delay. With a valid display tick count, three consecutive
   gaps of 3–10 ms establish a fast rate. Alternating short and long
   gaps remain eligible for cycle prediction. Without a tick count,
   keep the previous tolerance for skipped refreshes.
   Hosts observing clean refreshes may predict a long
   interval up to 64 ms and release a request immediately if a refresh
   arrives unexpectedly early. On-demand hosts never extrapolate a long
   pause. They occasionally sample early to detect hidden faster rates.
4. Recheck the live request and mode 2026 under the terminal lock on timer
   delivery. Cancellation, replacement and reset invalidate the deadline.
   A synchronized update postpones delivery until another opportunity.
   Timer dispatch itself never requests a GPU presentation.
5. After a timed on-demand reply, Rio can rearm the same timer for up to
   three more opportunities before the next snapshot. Each requires a
   fresh outstanding request. With a 16 ms period and 3 ms reserve these
   fall 29, 45 and 61 ms after the snapshot. Skip slots less than half a
   period ahead. Stop on idle, cancellation, a synchronized hold or a
   recovery timer at least 2 ms late. A new snapshot with a pending
   request replaces the schedule. A ready reply grants permission to
   produce newer output without guaranteeing the previous output was
   presented. Continue to apply all incremental writes in order.

On macOS, a pending request can arm sampling of up to three ticks of
the running CVDisplayLink. Rio keeps only the latest callback host time
so one skipped redraw need not invalidate the sample. Sampling adds no
display ticks or UI wakeups. With consecutive targets at the same nominal
rate, Rio measures cadence from their difference to exclude UI dispatch
jitter. A single observed tick suppresses the periodic early probe.
Rio remembers which of the last eight gaps covered a single native
tick. It skips the hidden-refresh inference for those gaps only. Two
ticks within 1 ms of one nominal period suggest a doubled refresh rate.
The tick count saturates at three, so Rio never divides by three.
A fresh sample can advance the
forecast to account for dispatch delay. Rio ignores samples older than
one period and clears the sample when the link stops. This estimates
the next redraw signal, not the physical presentation of a drawable.
The inactive link callback only checks a relaxed atomic flag.

This is a forecast from snapshots and a nominal rate. Variable refresh,
hidden windows and compositor stalls can make it wrong. Ordinary output
and capability probes never allocate a predictor or schedule its timer.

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
* A recording should omit callback traffic on replay. Blind forwarding
  across terminal streams risks ID collisions and misdirected replies.

Rio desktop supports the protocol by default. After a timed snapshot,
the renderer sends one absolute deadline to the existing PTY writer
before submitting GPU work. The writer drains input, then rechecks its
inbox under the terminal lock. When the inbox is empty and no UI query
is outstanding, it appends the timed reply directly to its output buffer.
Immediate replies send just the token through the writer inbox. Both paths
preserve the existing UI query fence.
If the terminal lock is busy, the writer retries after 1 ms. Occlusion
or a write backlog suppresses speculative recovery. A stream without
requests arms no timer and its writer retains an indefinite poll.

Rust librio hosts opt in via
`SurfaceDelegate::handles_frame_callbacks`. Call `RenderState::update_at`
when reporting every opportunity, including clean refreshes. Use
`RenderState::update_on_demand` for event-driven hosts. Both take a
monotonic snapshot time and period in microseconds. Hosts with a display
link can use `update_on_demand_with_target` with the last tick plus one
nominal period and a tick count since the previous sample. Pass zero for
unknown counts to apply the target only as a deadline cap. Use the returned
deadline to arm or replace one host timer. On expiry call
`dispatch_frame_callback` with the current time for single delivery.
On-demand hosts supporting recovery use `dispatch_event_frame_callback`
instead and rearm only for a returned deadline. Suppress recovery while
hidden. Continue to process input independently. A host without cadence information can use
`RenderState::update` at each render opportunity. VT-only hosts can use
`schedule_frame_callback` for continuous refreshes or
`schedule_event_frame_callback` on demand, then the corresponding
dispatch method under the lock.
Hosts unable to drive opportunities should leave support disabled.

A headless librio regression test injects ten bursts of 1,000 requests,
with one update per burst. Each burst now produces one host wakeup and
one reply carrying the latest token. An intervening text change appears in
that same snapshot. Previously the requests alone caused 10,000 wakeups.

For native librio hosts that opt in, a synchronized update split across
10,000 injected text writes produced 10,001 wakeups when the host serviced
each notification immediately. With a request pending before those writes,
the regression test now expects one wakeup at the end. Without a pending
request, ordinary injection retains its original wakeups, including after
discovery, cancellation or delivery. A split update starts a timeout thread if the surface has none
active. It checks the current deadline before releasing a stalled update.
An update contained in a single write skips the timer. WebAssembly hosts
still need to drive timeout checks through their own update loop.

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

## Reproducing the benchmarks

Run the following in a release build without the PTY feature.

```sh
cargo run --release -p librio --no-default-features --example frame_pacing -- --terminal
cargo run --release -p librio --no-default-features --example frame_stress
cargo run --release -p librio --no-default-features --example frame_discovery
```

The first benchmark exercises the actual timer policy with a simulated host
clock. Compare `callback` (unknown cadence) with `rio` (known cadence). The
stress fixture exercises immediate delivery and coalescing. The discovery
fixture tests unsupported peers. The older `--paced` and `--costs` simulations
are research controls. Their client-side hints are synthetic and never
transmitted. See [research notes](frame-callbacks-research.md).

## Codex integration experiment

The local harness uses Codex cfbdbdc, its 120 FPS scheduler, Ratatui diff
and terminal writer, a synthetic transcript, and librio. It delivers a new
update each simulated millisecond and 224 instead every 64th millisecond.
Over 2,048 ms this produces 9,184 updates. Median work over nine measured
runs excludes simulation and scheduler time. Average age measures the age
of the latest submitted model at each snapshot. All runs check the final
visible text. No physical display, GPU, PTY or model service is involved.

The following table compares the previous and revised scheduling policies
in milliseconds. The first two columns of results observe every refresh.
The on-demand simulation only takes snapshots after a submission. It
does not emulate macOS dispatch or supply native timestamps.

| Snapshot gaps (ms) | Prior Rio | Revised Rio | Revised on demand |
| --- | ---: | ---: | ---: |
| 8 | 4.02 | 4.02 | 4.02 |
| 16 | 2.10 | 2.10 | 2.48 |
| 33 | 2.48 | 2.48 | 3.27 |
| 16, 16, 16, 64 | 13.85 | 4.12 | 13.85 |
| 16, 16, 16, 16, 8 | 12.94 | 2.50 | 2.69 |
| Random 16/64 | 13.20 | 13.20 | 13.61 |
| Random 16/8 | 11.78 | 7.86 | 7.35 |
| 16 → 8 with stale nominal rate | 3.42 | 3.45 | 3.52 |
| Repeating stalls then steady | 5.82 | 3.79 | 6.09 |

The periodic stall case still peaks at 50 ms during learning. On the trace
where stalls stop, a wrong long forecast costs one repeated snapshot in 104.
The switch to 8 ms repeats 15 of 192 snapshots with both continuous policies.
The random traces use one deterministic seed. They exercise recovery, not
a statistical guarantee. Measure desktop presentation latency separately.
