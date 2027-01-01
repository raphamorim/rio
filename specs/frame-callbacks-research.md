# What to test next for OSC 8635

Historical experiments for the [draft](frame-callbacks.md). The timing
messages and client heuristics below are superseded. Current v1 uses a
single request and ready reply. The terminal schedules delivery.

## 1. Tell the producer about pacing

[Silkie's frame protocol](https://silkie.goblinreactor.com/frame-protocol.html)
is a close terminal precedent. Its OSC 777 subscription reports handoff of
updated frames with a sequence, timestamp and display period in microseconds
(zero for unknown). OSC 8635 can answer on a clean panel before submission.
An editor that waits for permission to produce its first change after an
idle request needs that distinction. Keep one-shot readiness independent
of presentation. Seek agreement on units and unknown values with Silkie.

[kitty's performance notes](https://sw.kovidgoyal.net/kitty/performance/)
describe different platform sources for display pacing.
[Android FrameTimeline](https://developer.android.com/reference/android/view/Choreographer.FrameTimeline)
and [Metal display links](https://developer.apple.com/documentation/quartzcore/cametaldisplaylink/update/targettimestamp)
distinguish a work deadline from expected presentation. A terminal may know
its scheduling interval without knowing either timestamp.

Try a separate, optional exchange. Bodies below omit OSC and ST.

    app  8635;frame;timing;?
    term 8635;frame;timing;v1
    app  8635;frame;timed;42
    term 8635;frame;tick;42;8333

Probe alongside the base query. A v1-only peer keeps working even when
the extension query is ignored. Never append fields to v1 ready replies.
The new request shares the one pending slot and reset rules with v1.
Replacing the request replaces its response format too. The final field
is an estimate of the interval between opportunities under continuous
load in microseconds. Zero means unknown. It carries no guarantee about
the time remaining on receipt. A client may draw immediately.

Use the frontend's actual scheduler. Do not copy Rio's 60 Hz fallback or
its macOS placeholder from [the router](../frontends/rioterm/src/router/mod.rs).
A throttled pane, compositor or multiplexer can run slower than the monitor.
Never infer the interval from time between sparse requests. On an unstable
clock, after resume or when changing monitors, invalidate stale estimates.
Allow hosts to decline timing. Avoid absolute timestamps and monitor IDs.

### Small simulation

Use 1,024 opportunities. Start with a draw at tick zero. Advance by eight
ticks per opportunity until opportunity index 512 + phase, then by eight,
four or two. Sweep phase 0 through 7. When due <= now, draw the model at
due and schedule again. Otherwise count a miss and retain the prior draw.
Count age as now minus the latest draw at each opportunity. Compare the
[example predictor](../librio/examples/frame_pacing.rs) with a scheduler
that reports the just-completed interval, including on the first reply.
Set due = now + max(1, interval - 1). The hint sees no future transitions.

| Measure | Current predictor | Ideal interval report |
| --- | ---: | ---: |
| Mean age at steady eight, ticks | 2.40 | 1.01 |
| Worst misses, eight to four | 3 | 1 |
| Worst misses, eight to two | 9 | 3 |

This assumes no delivery delay, accurate feedback and no rendering cost.
A one-tick safety margin is a simulation choice. A wall-clock client needs
to budget for both transport directions, scheduling and encoding. Compare
with immediate callbacks when that cost approaches the interval. A nominal
eight-tick hint frozen across a switch to four can miss every other poll
indefinitely. Preserve occasional early probes when the source is uncertain.

## 2. Remove redundant waits before adding more messages

[LoopTailor, NSDI 2025](https://www.usenix.org/conference/nsdi25/presentation/li-yang)
traces latency to repeated synchronization across a cloud gaming pipeline.
[POLYPATH](https://arxiv.org/abs/1608.05654) studies different latency
requirements for different interactions. These motivate terminal experiments,
not numerical predictions for editors.

* Handle key echo and caret movement immediately. Use callbacks to merge
  scrolling, diagnostics and syntax updates. Test typing during a scroll.
* [Adaptive Frame-Rate, NSDI 2023](https://www.usenix.org/system/files/nsdi23-meng.pdf)
  adjusts production to network and receiver conditions. Test local pacing
  when full round trips exceed one interval. A strict one-outstanding
  callback over a 40 ms round trip tops out at 25 replies/s even before
  terminal scheduling. Keep ordered deltas intact and merge unsent changes.

## 3. Make discovery and cancellation reliable

Try the [kitty discovery pattern](https://sw.kovidgoyal.net/kitty/multiple-cursors-protocol/)
of sending Primary Device Attributes after support probes. On peers that
answer in order, DA1 lets an editor stop waiting early. Retain the timeout
and tolerate replies reordered by proxies. This is a startup optimization,
never a display fence.

Test an optional cancel-by-ID for asynchronous producers. If request 43
replaces 42, delayed cleanup for 42 must leave 43 armed. A single client
writer can already implement this locally by checking the pending ID
before sending v1 cancel. Prefer that unless practical interop needs arise.

## Acceptance experiments

Compare immediate callbacks, current prediction and timed callbacks at
60/120/144/240 Hz, with 0/5/20/40 ms emulated RTT and jitter. Include a
stale hint, variable cadence, 2026 timeout, occlusion and resume. Measure
p50/p95/p99 key-to-snapshot latency, scroll age, bytes, missed opportunities,
CPU and idle wakes. Separately measure actual presentation where supported
using [Wayland presentation feedback](https://wayland.app/protocols/presentation-time)
or equivalent tooling. A ready reply alone cannot measure screen latency.
Reject timing as a default if stale feedback increases tail latency or if
the client continues to poll while idle.

## Periodic jitter and work estimates

Three useful approaches apply to different parts of the prediction problem.

* The [Linux menu governor](https://docs.kernel.org/admin-guide/pm/cpuidle.html)
  checks variance over eight idle durations before trusting a typical
  interval. For a terminal client, high variance should reduce confidence
  in a fixed cadence. A repeated short interval may be the very signal
  we want to preserve.
* [WebRTC NetEq](https://chromium.googlesource.com/external/webrtc/+/HEAD/modules/audio_coding/neteq/delay_manager.cc)
  uses a quantile and a forgetting factor to adapt its delay estimate.
  The terminal analogue is to keep evidence of short intervals beyond
  the fourth callback, gradually reducing its influence. Audio buffering
  and predicting the next draw have different objectives.
* [Chromium compositor timing history](https://chromium.googlesource.com/chromium/src/+/720dadbc215c229ce100bc408edb3aee03b0697e/cc/scheduler/compositor_timing_history.cc)
  estimates work using stage-specific duration percentiles. The example
  uses a high percentile for local preparation, separate from the estimate
  of how soon another opportunity could occur.

### Window length experiment

A standalone simulation varied both history lengths in the previous
fixed-slack predictor. Start at tick zero with a draw due immediately.
Use eight ticks between opportunities except every Nth interval, which
lasts four. On a delivered request, report the just-completed interval.
Keep the early probe every eighth reply. Run 1,024 opportunities with
no transport delay. Each entry counts missed opportunities.

| History | N = 5 | N = 9 | N = 17 | N = 33 |
| ---: | ---: | ---: | ---: | ---: |
| 4 | 203 | 112 | 59 | 30 |
| 8 | 0 | 112 | 59 | 30 |
| 16 | 0 | 0 | 59 | 30 |
| 32 | 0 | 0 | 0 | 30 |

For N = 5, extending the window from four to eight raised average
input age from 3.82 to 4.47 ticks. A longer minimum window postpones
the same failure and can make every ordinary frame older. The example now retains short gaps for eight replies alongside its
four-sample cadence estimate. This table describes the earlier experiment. A future experiment should compare a
decaying lower quantile with a phase-aware predictor that needs several
repetitions before committing to a pattern. Test changing periods, jitter
in the phase and transport stalls. Track age alongside misses.

## Recovery after a missed refresh

A virtual-clock experiment used Codex's scheduler, diff writer and librio
on-demand snapshots. Each run covered 2,048 ms of continuous changes.
Five seeds were used (123, 2529, 99991, 7777, 3859). The numbers below are
mean age of the latest submitted model at snapshot time in milliseconds
and mean draw count. They do not measure key-to-photon latency or CPU time.

| Refresh pattern | Unpaced | Current | Three extra opportunities | Client timeout |
|---|---:|---:|---:|---:|
| 16 ms | 4.02 / 229 | 2.48 / 129 | 2.48 / 129 | 2.68 / 129 |
| 33 ms | 4.95 / 229 | 3.27 / 63 | 3.27 / 63 | 8.10 / 84 |
| 25% 64 ms, otherwise 16 ms | 3.83 / 229 | 12.75 / 78.8 | 2.35 / 129 | 5.47 / 107.8 |
| Same, UI timers blocked after 16 ms | 3.83 / 229 | 12.75 / 78.8 | 12.75 / 78.8 | 5.47 / 107.8 |
| 25% uniform 24–80 ms, otherwise 16 ms | 4.06 / 229 | 11.55 / 86 | 4.31 / 121.4 | 6.29 / 110.8 |
| 20% 8 ms, otherwise 16 ms | 4.01 / 229 | 7.25 / 137.4 | 7.25 / 137.4 | 7.46 / 137.4 |

The harness released the application gate directly to simulate a reply
for an outstanding request at 29, 45 and 61 ms after the last refresh
on a nominal 16 ms clock. Each release required a fresh token and no
scheduled reply. With one or two opportunities the 64 ms test averaged
9.16 or 5.76 ms. Three opportunities align especially well with 64 ms.
The varied test gives a better sense of the remaining risk. Its mean
per-run p95 fell from 54 to 13 ms, compared with 8 ms unpaced.

The separate client experiment released the gate 20 ms after submission,
at most three times until a real reply. This assumed a runnable application
and writable transport. A universal 20 ms timeout hurts steady 33 ms
operation. Neither experiment anticipates an early refresh. The harness
knows refresh times even when the host skips an unchanged snapshot.
Production scheduling must use observable signals. No PTY congestion,
GPU presentation or real timer delivery was measured. Final grid text
matched across policies in all 210 runs.

[Wayland frame callbacks](https://wayland-book.com/surfaces-in-depth/frame-callbacks.html)
support separating animation pacing from direct input. Keep urgent edits
independent of the gate. [Vulkan mailbox](https://docs.vulkan.org/samples/latest/samples/performance/swapchain_images/README.html)
can replace a pending image. A terminal can coalesce model changes before
encoding but must preserve already encoded incremental writes.
[Update or Wait](https://arxiv.org/abs/1601.02284) studies freshness under
variable service times. [LoopTailor](https://www.usenix.org/conference/nsdi25/presentation/li-yang)
studies coordination across cloud gaming stages. Neither validates a
specific terminal timeout.

### Verification through the VT reply path

The same six traces and five seeds were replayed for unpaced Codex,
single delivery and bounded recovery (90 runs). This time the harness
called librio's dispatch methods and checked each OSC reply against the
outstanding token. The virtual host ran due timers before a simultaneous
snapshot. The first implementation increased mean age on blocked loops
from 12.75 to 16.14 ms for seed 123. A late recovery reply consumed the
request just as rendering resumed. Discarding recovery timers at least
2 ms late eliminated that regression on these traces.

| Trace | Single mean ms | Recovery mean ms | Recovery mean of p95s ms | Recovery draws |
|---|---:|---:|---:|---:|
| 16 ms | 2.48 | 2.48 | 9 | 129 |
| 33 ms | 3.27 | 3.27 | 18 | 63 |
| Random 64 ms stalls | 12.75 | 2.35 | 3.4 | 129 |
| Blocked UI | 12.75 | 12.75 | 50 | 78.8 |
| Random 24–80 ms stalls | 11.55 | 4.46 | 13.6 | 121 |
| Mixed 8/16 ms | 7.25 | 7.25 | 10 | 137.4 |

All final grid text comparisons passed. The timer still depends on the
host event loop. Real timer jitter, scheduling overhead and compositor
latency remain unmeasured. The 2 ms cutoff is an experimental choice.

### Dispatch outside the UI thread

In a 120-run variation of the Codex experiment, a worker dispatched the
live librio callback while the virtual UI stalled. A synchronous handoff
kept virtual time deterministic. During blocked 64 ms refreshes, mean age
fell from 12.75 to 2.35 ms (78.8 to 129 draws). Injecting 1 ms of delay
gave 2.34 ms. At 2 ms the recovery cutoff rejected the extra opportunities
and age reached 12.72 ms. Mixed refreshes remained at 7.25 ms with no
injected delay. These numbers model dispatch availability.

For real wakeup timing, run both commands on a native host.

```sh
cargo run --release -p librio --no-default-features --example frame_worker
cargo run --release -p librio --no-default-features --example frame_worker -- --poll
```

Each run creates 100 fresh surfaces. The snapshot thread sleeps for at
least 64 ms. A client submits another small write after each reply.
Age is measured at actual wakeup, including any oversleep by the UI.

| Wait primitive | Median slip | P95 slip | At least 2 ms late | All four submissions | Median age |
|---|---:|---:|---:|---:|---:|
| Thread sleep | 2.415 ms | 3.838 ms | 160/251 | 4/100 | 51.294 ms |
| Corcovado poll | 1.021 ms | 1.046 ms | 0/400 | 100/100 | 7.034 ms |

A missed recovery ends the chain, so the denominators differ. This is
one local run with an empty poll set and in-memory transport. The worker
uses a second RenderState solely to reach the shared terminal.

### Desktop PTY writer

The desktop now uses the existing PTY writer poll loop. Run the
wall-clock benchmark separately from the other tests to avoid contention.

```sh
cargo test --offline -p rio-vt --lib frame_writer_stall_benchmark -- --ignored --nocapture
```

With a recording PTY and one snapshot at the start of each 64 ms window,
99 of 100 trials completed four submissions and one completed two. The
latest submission at the fixed 64 ms deadline had median age 2.838 ms
and p95 age 3.273 ms. The writer thread, poll loop and reply sink are
real. The client immediately injects a small synchronized update for
each reply. No compositor, physical PTY or Codex rendering is involved.
The fixed deadline differs from the actual wake time used by frame_worker.

Separate tests cover a busy terminal lock, cancellation and replacement,
the UI query fence, occlusion and refused writes. UI-dependent queries
can still delay callbacks, and prolonged lock contention can prevent
recovery. No throughput measurements under sustained parser load were
made in this experiment.

### Mixed refresh intervals

On the five original virtual-clock seeds, using only the latest gap cut
mean age from 7.25 to 5.31 ms at 20% short intervals, but repeated
snapshots rose from 5.8 to 20 per run. Adding another opportunity at the
nominal period instead increased mean draws from 137.4 to 171 and raised
the average p95 from 10 to 15 ms. Neither policy was retained.

The selected on-demand adjustment delays a forecast by 1 ms when one
gap implies a half interval and seven match nominal within 750 µs.
At 20% short intervals mean age fell to 6.93 ms with unchanged draws,
repeats and p95. Stable 8, 16 and 33 ms and both stall traces were
unchanged. At 50% short intervals p95 rose from 14.6 to 14.8 ms and
repeats from 7 to 7.6. A second set of ten seeds was used to refine the
tolerance after a wider 1 ms tolerance hurt jittered traces.

| Second set | Mean age before / after (ms) | Average p95 before / after (ms) | Repeats before / after |
|---|---:|---:|---:|
| 20% 8 ms | 7.23 / 6.90 | 10 / 10 | 5.2 / 5.5 |
| 50% 8 ms | 6.63 / 6.58 | 14.7 / 14.6 | 5.2 / 5.6 |
| 20% 7–9 ms, otherwise 15–17 ms | 7.95 / 7.95 | 12.4 / 12.4 | 6.3 / 6.3 |

These are synthetic Codex and librio runs with a 1 ms virtual clock.
The adjustment is one clock tick. Its real-world effect is unverified.

### Native display-link samples after skipped redraws

On macOS the first sampled tick could expire before the next snapshot.
The revised sampler keeps the latest of three existing callbacks, then
goes dormant. Two low host-time bits store the remaining budget. The
timestamp rounds down by at most three host ticks. The callback publishes
with one relaxed compare-and-exchange and never retries on contention.

Run the live test from a macOS session with an active display.

```sh
cargo test -p rio-window --lib frame_callback_skipped_ticks -- --ignored --nocapture
```

The test estimates the period from 32 display-link gaps, then sleeps for
one, two or three periods between reads. The median tick gap was 16.669 ms
before and 16.667 ms after. Each cell counts fresh targets in 32 polls.

| Requested sleep | First tick | Latest of three |
|---|---:|---:|
| One period | 26 | 32 |
| Two periods | 0 | 31 |
| Three periods | 0 | 27 |

Sleep can overshoot. This live 60 Hz measurement covers target availability
only. It does not measure target error, Codex frame age or 8/16 ms switching.
The period remains a forecast. CoreVideo's videoRefreshPeriod is nominal,
so the scheduler cannot treat it as advance notice of a variable-rate tick.

### Separating display cadence from dispatch delay

An on-demand Codex simulation delayed each snapshot 0–3 ms after the
display tick. The baseline capped the forecast with the latest of three
tick samples. The revision also used consecutive target differences
and tick counts. Both used the same target, without future interval
information. The virtual clock used millisecond steps over 2,048 ms.
The five seeds were 4235, 908, 393, 723 and 112. Per-run p95 values
are averaged. These results have a different delay model from earlier
tables and measure submitted model age at the snapshot.

| Display pattern | Mean ms before / after | P95 ms before / after | Draws before / after |
|---|---:|---:|---:|
| 16 ms | 4.16 / 3.61 | 9 / 5 | 129 / 129 |
| 33 ms | 4.92 / 3.98 | 17 / 5 | 63 / 63 |
| Variable stalls | 6.15 / 5.74 | 15.2 / 15.2 | 119.4 / 119.4 |
| 20% 8 ms, otherwise 16 ms | 8.12 / 7.48 | 13 / 12.6 | 137.8 / 138.2 |
| Equal probability 8 or 16 ms | 7.05 / 6.90 | 14.2 / 14.8 | 163.2 / 163.2 |
| Alternating 8 and 16 ms | 6.11 / 5.59 | 11 / 12 | 170 / 170 |
| Switch every 32 ticks | 6.01 / 5.06 | 13 / 12 | 147 / 162 |

Repeated snapshots during switches fell from 30 to 15. The two p95
regressions remain. Subtracting dispatch delay again from a repeating
forecast raised alternating mean age to 7 ms with no p95 benefit, so
that change was discarded. Real macOS tests validate sample capture
and bounded counts. They do not measure end-to-end rendering latency.

### Alternating refresh rates

The fast-rate shortcut fired before cycle detection. In an 8/16 ms
alternation, every five samples ending in a short gap contained three
short gaps. The shortcut issued an immediate reply just before a long
interval. With valid native counts, require three consecutive short gaps
before switching to immediate replies. The snapshot-only path is unchanged.

A second experiment added a 1 ms timer delay, varied UI dispatch delay
from 0 to 3 ms, and used ten fresh seeds (19, 6403, 857, 5509, 1739,
828, 9991, 12, 784, 1521). The benchmark uses 2,048 virtual ms per run.
Each cell compares the previous native scheduler with the revised one.

| Delayed timer trace | Mean age ms | Mean p95 ms | Repeated snapshots |
|---|---:|---:|---:|
| Alternating 8/16 | 7.42 → 5.90 | 15 → 15 | 14 → 14 |
| Alternating 16/8 | 7.55 → 6.14 | 15 → 15 | 14 → 14 |
| Random equal 8/16 | 7.68 → 7.11 | 15.4 → 14.8 | 12.7 → 15.6 |
| Random equal 7–9/15–17 | 7.77 → 7.14 | 15.8 → 14.1 | 10.1 → 12.3 |
| Random 20% short | 8.44 → 8.41 | 14.4 → 14.2 | 10 → 10.1 |
| Switch every 32 ticks | 4.86 → 4.79 | 11 → 11 | 14 → 14 |

Stable 16 ms, stable 33 ms and variable stalls were unchanged. On the
random equal trace, draws fell from 160.1 to 157.1 while repeats rose.
This is a freshness versus smoothness tradeoff. Neither experiment
measures physical display latency.

On the original five seeds with punctual timers, alternating mean age
fell from 5.59 to 2.87 ms and p95 from 12 to 5 ms at 170 draws. Random
equal 8/16 ms mean age fell from 6.90 to 6.18 ms and p95 from 14.8 to
12.2 ms. Repeats rose from 6.2 to 7.8. The 20% short trace improved
from 7.48 to 7.38 ms and p95 from 12.6 to 12 ms.

### Overlapping UI and timer delays

A 16 ms native target can leave plenty of time even as an inferred 8 ms
refresh approaches. After 3 ms of UI delay, a callback scheduled 5 ms
from the snapshot can already be too late. For short forecasts the
scheduler now advances the deadline by the smaller of recent timer slip
and UI delay beyond 2 ms. No new timers or samples are required.

The same ten-seed, 1 ms delayed timer experiment gave these averages
over 2,048 virtual ms. Repeats count snapshots without a new submission.

| Trace | Mean age ms | Mean p95 ms | Repeats | Draws |
|---|---:|---:|---:|---:|
| Alternating 8/16 | 5.90 → 3.12 | 15 → 5 | 14 → 2 | 158 → 170 |
| Alternating 16/8 | 6.14 → 3.06 | 15 → 5 | 14 → 1 | 157 → 170 |
| Random equal 8/16 | 7.11 → 6.62 | 14.8 → 12.3 | 15.6 → 12.0 | 157.1 → 160.6 |
| Random equal 7–9/15–17 | 7.14 → 6.86 | 14.1 → 13.2 | 12.3 → 9.3 | 161.5 → 164.5 |
| Random 20% short | 8.41 → 8.39 | 14.2 → 13.5 | 10.1 → 9.4 | 132.4 → 133.1 |

Steady 16 and 33 ms were unchanged. Variable stalls and rate switching
each gained 0.02 ms of mean age. Alternating p95 with punctual timers
remained 5 ms. An unconditional correction had increased mean age on
the punctual 20% short trace from 7.38 to 7.57 ms and was discarded.

A separate ten-seed check with 0–4 ms UI delay and 0–1 ms timer delay
reduced repeats from 22.6 to 14.6 on equal random 8/16 ms intervals.
Mean age fell from 8.27 to 7.42 ms and draws rose from 149.5 to 157.5.
Switching mean age increased from 5.42 to 5.49 ms. The virtual clock
has 1 ms resolution. These measurements do not establish physical
presentation latency or energy cost.

### A slow native tick versus a skipped refresh

With a 16 ms nominal period, a 24 ms gap could include an 8 ms tick
followed by a 16 ms tick. When two consecutive native timestamps and
the tick count establish a single tick, that inference is incorrect.
Rio now keeps one bit per recent gap so the distinction survives later
snapshots. Missing or multiple ticks preserve the prior fallback.

In the 24–80 ms variable interval simulation, the host models each
long interval as one display tick. Each row averages ten seeds over
2,048 virtual ms. The two variable timer runs used different seeds.

| UI delay | Timer delay | Mean frame age ms | Mean p95 ms | Draws |
|---|---|---:|---:|---:|
| 0–3 ms | 1 ms | 6.31 → 5.65 | 15.6 → 15.6 | 119.2 → 119.2 |
| 0–4 ms | 0–1 ms | 6.38 → 5.81 | 15.3 → 14.4 | 119.9 → 120.0 |
| 0–5 ms | 0–1 ms | 6.48 → 6.09 | 14.8 → 14.4 | 120.1 → 120.1 |

The change did not reduce repeats in random 8/16 ms traces. A more
aggressive timing adjustment improved one set but raised mean age
from 6.73 to 6.94 ms on another. An extra callback raised jittered
draws from 159.4 to 190.7 and repeats from 9.5 to 13.9. Both were
discarded. A UI stall with continuing native ticks is a separate case.

### Allocation and CPU review

The native writer used to allocate a formatted String and send it back
through its own channel on each timed reply. It now appends to the output
buffer after checking the inbox and UI query fence. Immediate replies
carry the numeric token through the channel. The ordinary parser reply
sink now stores the sender directly, removing a boxed closure per PTY.
The synchronous librio transport encodes on the stack. A deferred glyph
reply, a custom sink, an owned UI event or growth of a writer buffer can
still require storage. The clock is allocated on the first request.

A release build used a counting allocator with a nonallocating delegate,
no PTY or graphics, and the maximum u32 token. Each iteration injected
one request, ran RenderState::update and checked every reply byte. Seven
runs of five batches discarded the first batch of each run. The median
of 28 warmed batches changed from 237.68 to 226.73 ns per update. Each
batch of 100,000 updates went from 100,000 allocations to zero. The first
new batch still allocated twice during initialization. A separate check
of the PTY formatter alone with an existing buffer also went from 100,000
allocations to zero. Neither result covers allocations inside a caller's
delegate, the transport channel or a complete graphical frame.

Cycle detection now finds the first nonuniform prefix once and checks
the last required sample for each length. Newest-first samples are
contiguous and every recorded gap is positive. The old and new clocks
returned identical deadlines over 700,000 synthetic decisions. Release
microbenchmark medians in ns per schedule, timer, delivery and request
iteration used alternating order and 250,000 iterations per batch.

| Trace | Before | After |
|---|---:|---:|
| Stable 16 ms | 102.64 | 72.84 |
| Alternating 8/16 ms | 91.29 | 66.41 |
| Random equal 8/16 ms | 85.63 | 61.92 |
| Variable stalls | 86.36 | 59.40 |
| Stable 8 ms | 28.66 | 28.67 |

A recording PTY completed four submissions in all 100 simulated 64 ms
UI pauses. Median submission age was 2.860 ms and p95 was 3.339 ms.
These are local measurements. The earlier 99/100 run had similar age,
so the measurements do not establish an end-to-end latency improvement.
