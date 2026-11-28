# Developer guide

The measurable criteria for promoting a build beyond experimental status are
defined in the [release gates](release-gates.md).
Live test records are kept as dated reports under [`validation/`](validation/).

## Architecture

The [downstream playback control contract](post-volume.md) describes IPC,
first-command migration, user gain, restoration, and crash-recovery limits.

The [loudness dynamics design](loudness-dynamics.md) documents the three layers,
their timing and gain rules, percentile semantics, handover/reload ownership,
and worked recovery timelines. Its
[implementation check record](validation/2026-11-12-loudness-dynamics.md)
separates verified behavior from deployment and release qualification.

Every PipeWire media stream gets independent controller state. Application
identity is retained for policy and display, but does not collapse multiple
streams into one gain control. Playback and capture are separate domains, so a
browser's output and microphone capture cannot modify each other's state.

Playback targets `-16 LUFS`; capture independently targets `-18 LUFS`. Both
domains cap boost at `+6 dB` and increase gain at no more than `0.2 dB/s`
(`+1 dB` per five seconds). Playback retains its `-50 LUFS` gate, `0.75 LU`
deadband, and `24 dB` maximum cut; capture retains its `-55 LUFS` gate,
`1.0 LU` deadband, and `18 dB` maximum cut. These are generic directional
defaults, not per-application tuning.

Measurement is incremental and does not retain raw audio. The real-time meter
keeps K-weighting state and fixed momentary and short-term windows. Each stream
keeps a bounded 30-second history of momentary 400 ms source-loudness blocks.
The 100 ms main-controller tick uses the history's P90 as its reference and
computes an absolute gain target rather than accumulating the same loudness
error repeatedly. P90 is the rank threshold at or below which roughly 90% of
the observations fall, not the maximum and not an upper-decile mean. A single
spike need not immediately affect a populated 30-second P90 history.

The audio path independently applies an immediate fast cut based on current
momentary loudness, without waiting for the percentile or the next controller
tick. A fast cut starts a 1-second hold before upward recovery is allowed.
This hold is separate from percentile/history behavior. The main controller
inherits the applied attenuation; a stale higher target must not snap gain
back after a cut. Recovery is subject to the same `0.2 dB/s` upward limit.

Downward controller changes have no ramp by default. The optional legacy
`cut_rate_db_per_second` accepts an explicit positive rate for compatibility
with the main controller; omitting it selects immediate cuts. It never slows
the audio-path fast cut. Normalization changes and their hold do not replace
the final true-peak limiter or change its fixed 10 ms lookahead. Digital LUFS
and peak limits are not a medical hearing-safety guarantee or a measurement
of sound pressure at the listener.

Playback normalization belongs upstream of the system mixer. The controller
must never compensate for master output gain: changing master volume should
preserve stream balance while applying the system volume curve to the complete
mix.

### Source layout

The Rust tree follows subsystem ownership rather than implementation type:

- `normalization` owns policy, controller state, per-stream control, metering,
  gain, and true-peak DSP;
- `pipewire` owns graph discovery, native filters, and transactional routing;
- `daemon` owns orchestration, discovery policy, recovery coordination,
  reporting, process metrics, and runtime configuration overlays; and
- `ipc`, `status`, and `monitor` remain at the crate root because they form the
  shared control-plane contract used by both the daemon and CLI clients.

`normalization::control` intentionally keeps its configuration, policy,
controller, and controller-bank types together. Their production implementation
is compact, configuration updates are validated and applied transactionally,
and splitting them would introduce cross-module coupling without creating a new
ownership boundary.

The crate root retains the module paths exported by `v0.1.0` as compatibility
re-exports. New internal code uses the nested canonical paths. Module-path
compatibility does not imply that controller configuration structs are unchanged;
the dynamics implementation adds fields and makes the legacy cut rate optional.

## PipeWire backend

The daemon uses native PipeWire filters rather than recording monitor streams
through PulseAudio compatibility APIs. One shared PipeWire core owns registry
tracking, transient links, and per-stream filters. Each filter measures its
pre-gain signal, applies immediate normalization cuts and rate-limited upward
gain recovery, and finishes with a linked-channel `-1 dBTP` guard. The guard
uses the BS.1770 four-times
oversampled detector, a fixed 10 ms lookahead, immediate attenuation, and a
smooth release. Its peak window and sample delay are allocated before the
filter becomes active, so the real-time callback does not allocate. One linked
gain preserves stereo balance.

Loudness meters and limiter state for 22.05, 32, 44.1, 48, 88.2, 96, and
192 kHz are constructed before a filter becomes active. These are the rates
supported by the current meter backend. A graph-rate switch resets and selects
one of those retained states; the process callback never constructs or drops
DSP state. Another graph rate, including 176.4 kHz, fails open by slewing
normalization to unity and bypassing metering and limiting rather than
allocating on the real-time thread.

Route installation is transactional: create and confirm replacement links,
remove the original direct links, then activate the filter. Failure restores
the direct route and releases replacement links. Shutdown performs the inverse
order. Active routes are reconciled against registry changes so device moves
and relinks do not leave stale filters in the graph.

The implementation and tests enforce that it:

- never links playback control to capture or monitor sources;
- keeps every stream control loop independent;
- bypasses cleanly without interrupting playback;
- never writes controller gain into WirePlumber's persistent stream volume.

Wine and Proton expose ordinary PipeWire application streams, but their
identity metadata is not consistent enough to treat process names as stable
keys. Policy matching therefore uses the application identity reported by
`loudnessd --list-streams`, not the inherited Wine client process name.

The last requirement follows from the retired prototype: it wrote a 200%
Chromium stream volume through `pactl`, and WirePlumber restored that broad
application-level value onto later Chromium streams.

## Configuration and runtime control

The daemon receives its baseline configuration through `--config PATH` and
never rewrites that file. The NixOS module normally generates the file in the
Nix store, but can pass an externally managed file through
`services.loudnessd.configFile`.

The generated TOML is a separate host-configuration derivation, not part of
the application package. This keeps the `loudnessd` binary identical and
cacheable across machines while allowing each NixOS system closure to carry
its own policy.

Both directional TOML sections expose `history_window_seconds = 30.0`,
`history_percentile = 90.0`, and `fast_cut_hold_seconds = 1.0`. The corresponding
typed NixOS options are `historyWindowSeconds`, `historyPercentile`, and
`fastCutHoldSeconds`. History duration must be in `(0, 300]` seconds, percentile
in `(0, 100]`, and hold duration non-negative. Rust validation also rejects
non-finite numeric values. `cutRateDbPerSecond` has type `nullOr float` and
defaults to `null`; the module filters null controller values before TOML
generation because TOML cannot represent null. Explicit positive legacy rates
are rendered, not silently discarded. `configFile` remains authoritative:
generated settings and their controller-range assertions do not override an
external file, whose contents are validated by the daemon.

Runtime control uses a mode-`0600` per-user Unix socket and a `loudnessd msg`
client, following the command pattern used by compositors such as Niri.
Runtime changes are overlays held in daemon memory. They disappear on restart
unless the user exports the merged effective configuration with
`loudnessd msg export` and deliberately persists it. Export writes TOML to
standard output; it does not mutate the baseline configuration.

The command contract includes status, reload, enable, disable, setting or
resetting one application's directional policy, and exporting effective
configuration. `reload` rereads the original `--config` path. Requests have a
bounded read time so an incomplete client cannot stall the control loop.

## Graph ownership and cleanup

Every processing node and replacement link is owned by the daemon's PipeWire
connection and is non-lingering. Disabling or stopping processing first
creates lingering direct links, deactivates each filter, then removes the
daemon-owned replacement links and nodes. Lingering is intentional for restored
direct routes: otherwise a clean daemon disconnect would silence the stream.

Registry objects for one stream can arrive across several main-loop iterations.
Discovery therefore requires the same complete channel layout and direct
endpoints to remain stable for 500 ms before creating a filter. A missing port
or link resets that window. This prevents a partially announced
stereo or multichannel stream from being routed as if it were complete mono.

For playback with several destinations, each channel has one link from the
application to the filter and one link from the filter to each destination.
On a route change, the daemon restores the surviving direct paths before
retiring the old filter, then plans a replacement from the live graph.
It does not recreate a detached leaf when the channel's shared link and
another leaf are still present. If all replacements are missing and no
new direct route supersedes them, it attempts to repair the original paths
whose endpoints survive. Capture still requires one upstream route per channel.

Venmic's capture and playback helper nodes stay direct. For a recognized
share path, the daemon checks every linked channel and contributor before
suppressing final capture processing. An explicit positive capture policy
for the receiving application overrides that suppression.

`loudnessd msg disable` performs the same ordered bypass and teardown while
leaving the daemon available for inspection and later re-enablement. Processing
must fail open: an internal error restores the original route rather than
interrupting application audio.

If direct-link restoration or filter deactivation fails, the daemon retains
the active filter, replacement links, controller state, and recovery-journal
entry instead of dropping the only working route. A failed runtime disable or
configuration change reports an error and keeps normalization enabled. A failed
shutdown returns an error so the service manager can restart the daemon and
replay the journal; it never reports a clean stop after losing route ownership.
Restored lingering direct links retain a client proxy only while at least one of
their server-side link IDs exists. The control loop prunes sets after PipeWire
removes their globals, preventing repeated reloads or route moves from retaining
stale proxies indefinitely. Failed or unconfirmed multi-channel restoration
explicitly destroys every partially created lingering global before returning.

Before removing any original link, the daemon atomically records all direct
endpoints in a mode-`0600` runtime journal. A restarted daemon validates that
the recorded ports still exist, restores missing direct links, and only then
resumes discovery and normalization. PipeWire service restarts propagate to
the NixOS user unit, preventing object IDs from being reused across a server
restart. On restart, missing endpoints are discarded per link; another
branch can still be restored. Already-direct and confirmed restored links
clear their recovery entries. Failed restorations remain in the journal.

## Validation

### Playback fan-out

Run with an optimized daemon, Python, D-Bus, PipeWire command-line tools,
and WirePlumber:

```sh
dbus-run-session -- python3 tests/live/playback-fanout.py ./target/release/loudnessd --with-share
```

This disposable graph checks one filter feeding two sinks, disable and
shutdown restoration, live branch additions and removals, and crash recovery
when one endpoint is gone. The share case checks an actual PipeWire loopback
and virtual source, explicit capture opt-in, and a mix with an unnormalized
contributor.

### Inspector smoke test

Run the release inspector in a pseudo-terminal against a private PipeWire
server:

```sh
dbus-run-session -- python3 tests/live/inspect-read-only.py ./target/release/loudnessd
```

Use the candidate package's `bin/loudnessd` to test the packaged command.
To check compatibility with a different daemon build, pass its executable as
the second argument. Use an optimized daemon for the live graph fixture.
The test needs Python with `pyte`, plus PipeWire tools and WirePlumber on
`PATH`. The private graph
contains two managed playback streams, one bypassed playback stream, and a
capture stream, all synthetic. The test checks
that the inspector displays these routes with and without the daemon, restores
the terminal on exit, and leaves the graph links and volume controls unchanged.
It does not connect to desktop audio.

### Inspector performance

Run the paired benchmark with an optimized binary and Python with `pyte`:

```sh
python3 tests/live/inspect-benchmark.py ./target/release/loudnessd > results.json
```

The benchmark uses private PipeWire and D-Bus sessions. It alternates
inspector-on and inspector-off intervals for 4 and 20 synthetic playback
streams. The report separates command-to-visible latency from the time
between receiving the updated status and rendering it.
It includes startup latency,
CPU use, sampled memory, PipeWire error counters, synthetic capture
continuity, and graph and volume comparisons. A nonzero exit reports a trial
failure in the JSON rather than omitting it.

Check host load and off-interval errors before comparing the two conditions.
Errors between measurement windows are listed separately. Use
`--quantum 2048` to test a larger buffer on the private graph; the default
is 1024 frames at 48 kHz.
Use the same release binary, PipeWire version, and trial settings on both
sides of a code comparison. The capture check detects throughput gaps and
whole zero blocks, not every possible audio fault. Short-lived child
processes can finish between memory samples.

Pure tests cover loudness windows, controller convergence, channel-independent
policy, gain continuity, peak limiting, route planning, transaction rollback,
runtime overlays, deterministic export, and socket ownership. Ignored live
tests exercise registry discovery, filter registration, transient link cleanup,
and install/bypass transactions against a running PipeWire session using only
disposable nodes. A live two-channel sample-flow test through a disposable null
sink also verified runtime disable, clean bypass, forced process termination,
journal restoration on restart, and resumed normalization. A separate
two-channel capture test linked only the null sink's monitor ports to a
discarding client and verified capture filter insertion and clean bypass.

The process callback acquires every PipeWire DSP buffer exactly once per port
and cycle, then reuses that pointer for metering, gain, and peak limiting.
Calling `pw_filter_get_dsp_buffer` more than once for the same port dequeues
different buffers and previously caused one processed quantum followed by
silence. Unit coverage enforces the one-acquisition invariant and verifies
that one temporarily unavailable channel does not discard other available
buffers.

The Nix flake checks Rust formatting, Clippy, the package test suite, dependency
licenses and source policy with cargo-deny, the live harness with ShellCheck,
and the NixOS module, including its generated immutable TOML and
graphical-session user unit. Focused module checks parse the generated TOML to
verify both domains' defaults, history/hold overrides, omission of the default
cut-rate key, and preservation of explicit legacy rates. They exercise invalid
controller ranges, valid boundary values, and authoritative external config
preservation even when unused generated settings are invalid. These checks
use a stub package and do not execute the daemon or require a Rust rebuild.
CI does not execute live PipeWire tests or the soak harness against runner
hardware.

The current live-suite evidence is recorded in
[`validation/2026-09-17-live-pipewire-suite.md`](validation/2026-09-17-live-pipewire-suite.md).
PipeWire disconnect detection, stale-journal rejection, and systemd recovery
are recorded in
[`validation/2026-09-17-pipewire-restart.md`](validation/2026-09-17-pipewire-restart.md).
Private playback and duplex-capture graph-rate results are recorded in
[`validation/2026-09-17-sample-rate-matrix.md`](validation/2026-09-17-sample-rate-matrix.md).
A real Chromium Web Audio pause/resume result is recorded in
[`validation/2026-09-17-browser-pause.md`](validation/2026-09-17-browser-pause.md).
Concurrent application exit during ordered bypass is recorded in
[`validation/2026-09-17-bypass-exit.md`](validation/2026-09-17-bypass-exit.md).
The revised playback target and real browser WebRTC capture probe are recorded
in [`validation/2026-09-17-target16-webrtc.md`](validation/2026-09-17-target16-webrtc.md).
The bounded playback gain-path qualification is recorded in
[`validation/2026-09-17-gain-path-qualification.md`](validation/2026-09-17-gain-path-qualification.md).
The server-owned strict playback fixture qualification is recorded in
[`validation/2026-09-17-realtime-playback-fixture.md`](validation/2026-09-17-realtime-playback-fixture.md).

`tests/live/audio-soak.sh` starts a private PipeWire daemon and a policy-only
WirePlumber instance in a temporary runtime directory. Playback mode drives two
varied 48 kHz stereo playback streams from pull-driven server-side generators,
through server-loaded persistent loopback application nodes, and into a
disposable null sink. Every fixture-processing node therefore runs on the
private PipeWire daemon's real-time data loop. The source levels and waveforms
cycle through quiet, loud, silent, and intermittent intervals without an
ordinary-priority file-feeder or transport process.
Capture mode uses one application identity with simultaneous playback and
capture streams; disconnect mode requires a normal error exit when the private
PipeWire server disappears with an active managed route; lifecycle mode
exercises process and configuration recovery; limiter mode drives deterministic
low-average, high-crest material; memory mode drives eight independent stereo
playback applications from server-side generators and persistent loopbacks.
Hardware monitors are not loaded. The private graph retains normal PipeWire
scheduling so callback timing represents the production daemon while its
runtime directory, daemon, IPC socket, fixtures, and recovery journal remain
isolated from desktop applications and hardware.

Before monitoring, the harness assigns distinct non-default fixture volumes,
snapshots each stream's complete PipeWire `Props` control state, and destroys
and replaces the sink while every application stream remains alive. Replacement
is identified by PipeWire object serial rather than its recyclable global ID,
and every managed route must return healthy. Playback and memory modes detach
only their private generators before the deliberate fault, then attach fresh
generators to the same persistent application nodes while the graph is
suspended. This prevents fixture buffer starvation from obscuring route
recovery and still requires loudnessd to recover the original application
streams. The harness
also snapshots the post-recovery target. After pause/resume and monitoring, the
complete volume, mute, channel-volume, soft-volume, monitor-control, and target
state must match exactly. A mismatch retains before-and-after diagnostics and
fails the run.

Monitoring requires exactly the active-stream count for its selected mode. The
harness retains NDJSON status, private server and session-manager logs, and one
continuous `pw-top` timeline spanning the monitoring interval. That timeline
uses PipeWire's one-second profiler interval, matching `pw-top`'s batch output
cadence without profiling every graph quantum. It must contain every required
node. Strict playback and memory modes enforce
continuity for each generator, loopback transport, application stream,
loudnessd filter, and the replacement sink. Capture, lifecycle, and limiter
modes enforce continuity for their fixture and loudnessd filter nodes. All
allow at most two initial recovery errors and require a zero error-counter
increase afterward. The retained
`*.profiler-errors.tsv` artifact labels each node's role and whether its
counter is enforced, separating bounded recovery history and observational
fixture scheduling from daemon continuity failures. Recovery behavior is also
recorded separately.
Private service logs must contain no error entries, and no audio is retained.
Its exit trap removes the complete private runtime and never starts, stops, or
reloads the user's ordinary PipeWire or loudnessd services.

`tests/live/hardware-rate-matrix.sh` complements the private graph with an
explicit physical-device check. It takes PipeWire target names and readable
`/proc/asound/card*/stream*` files rather than embedding a host's device names.
The running PipeWire core must be started with every requested rate in
`default.clock.allowed-rates`; metadata cannot widen that startup capability.
For every requested rate the harness forces the live graph clock, starts a
disposable playback or capture client, and requires all of the following:

- the graph and physical USB clock match the requested rate;
- loudnessd installs a healthy streaming route and its meter sequence advances;
- the application stream's complete `Props` control state remains unchanged;
- the temporary managed route disappears after the client exits; and
- the original allowed-rate list remains unchanged, the forced-rate setting is
  restored, and every still-live pre-existing managed route recovers before
  the harness reports success.

For example, with explicit output and input targets:

```console
tests/live/hardware-rate-matrix.sh \
  "$(command -v loudnessd)" "$(command -v sox)" ./hardware-rate \
  OUTPUT_NODE /proc/asound/cardN/stream0 \
  INPUT_NODE /proc/asound/cardM/stream0 \
  44100,48000,88200,96000,192000 \
  44100,48000,88200,96000
```

This is intentionally not a CI check: changing `clock.force-rate` interrupts
the active desktop graph, and the playback fixture reaches the selected
physical output at a low level. Run it only during an announced interruption
window. Its exit trap restores the prior rate and runtime policy overrides on
success, failure, or interruption. A same-rate 48 kHz run is useful for
qualifying the harness mechanics, but does not replace the full hardware
matrix required by the release gates.

`tests/live/suspend-resume.sh` is an optional operator diagnostic, not a release
gate. It must never be started autonomously. It requires explicit operator
direction immediately before use, one or more already-active healthy managed
streams, and a command that returns only after the host resumes:

```console
tests/live/suspend-resume.sh "$(command -v loudnessd)" ./suspend-resume 1 \
  -- sudo rtcwake -m mem -s 45
```

Before suspension it snapshots structured daemon status, the PipeWire graph,
and every managed application's complete `Props` control state. After resume it
allows up to 60 seconds for recovery, then requires the same application node
identities, healthy streaming routes, advancing meter sequences, unchanged
controls, and the original loudnessd process identity. The final graph must
contain exactly the filter nodes reported by daemon status, with no missing or
stale loudnessd DSP node. The retained summary includes both full status
snapshots and the measured suspend wall time. A no-op command qualifies the
harness assertions only. Routine development and release qualification do not
require or authorize an actual system suspend.

The following native desktop results predate the 30-second P90 dynamics and
`+6 dB` boost cap. They document historical routing and gain behavior, not
qualification of the current defaults. Native desktop validation on NixOS
additionally covered:

- two simultaneous Chromium playback streams with independent `-10.99 LUFS`
  and `-31.14 LUFS` source levels, which settled at `-1.50 dB` and `+17.40 dB`
  gain without changing either stream's persisted 100% volume;
- a real PipeWire capture client connected to the default microphone and
  writing to `/dev/null`, which stayed near the capture silence gate and did
  not receive an inappropriate boost;
- runtime disable and re-enable while a native playback stream remained
  active, including direct-route restoration and filter reinsertion;
- a playback stream created while a muted HDMI sink was the default, whose
  filter outputs followed HDMI before the USB default was restored; and
- compositor focus changes between monitors, which did not change source
  loudness, reset controller state, or interrupt processing.

Post-fix release validation also covered continuous sample flow through both
directions at 100% stream volume:

- a 15-second synthetic playback stream measured `-27.09 LUFS`, reached
  `+13.40 dB` normalization gain, and remained continuous apart from the
  expected initial and route-transition quanta;
- a 15-second synthetic capture stream measured `-27.55 LUFS`, reached
  `+7.35 dB` gain, and remained continuous through filter insertion; and
- live Skyrim playback under Wine matched the `TESV: Skyrim` application
  identity, reached `+14.80 dB` gain from a roughly `-38.40 LUFS` source, and
  kept the application stream at exactly 100% volume.

Changing the physical sink from 25% to 20% and back left source LUFS and
normalization gain unchanged, confirming that master volume remains downstream.
The deployed systemd user service also restarted cleanly during NixOS activation
without restarting PipeWire or the compositor.

Before a stable release, validation still needs subjective sustained listening
across varied content and non-silent hardware-backed capture coverage. Named
applications in the validation records are examples of PipeWire stream
behavior, not application-specific release targets.

## Playback calibration

The initial playback target was calibrated from the official YouTube upload of
Rick Astley's "Never Gonna Give You Up" in an isolated Chromium profile. The
test bypassed EasyEffects and routed Chromium directly to PipeWire at 100%
stream gain. Every accepted sample reported the expected video ID, no active
advertisement, 100% YouTube UI volume, and 100% PipeWire stream volume.

| Segment | Integrated | Loudness range | True peak |
| --- | ---: | ---: | ---: |
| Post-intro, 28 seconds | -14.0 LUFS | 2.0 LU | -1.3 dBFS |
| First chorus, 48 seconds | -12.5 LUFS | 2.6 LU | -2.3 dBFS |
| Second chorus, 108 seconds | -12.9 LUFS | 4.7 LU | -2.6 dBFS |
| Final chorus, 163 seconds | -13.9 LUFS | 1.1 LU | -1.9 dBFS |

The chorus samples average `-13.1 LUFS`, which originally became the playback
target. Live use showed that this treated the loudness of an already loud
master as the desired level for every source: ordinary Helium content around
`-21 LUFS` received about 7 dB of boost and repeatedly approached the true-peak
limiter. The generic target was therefore lowered to `-16 LUFS`, preserving
roughly 3 dB more headroom while still lifting quiet sources. A near-silent
Chromium auxiliary stream measured `-56.2 LUFS`, so the playback silence gate
remains `-50 LUFS` to avoid boosting utility streams.

PipeWire's monitor tap is before sink volume. For a linear sink gain `g`, a
steady source that reaches the target without hitting gain or limiter limits
has the following expected digital level after the sink:

```text
effective_lufs = target_lufs + 20 * log10(g)
```

| Sink volume | Attenuation | Expected level at -16 LUFS |
| --- | ---: | ---: |
| 10% | -20.00 dB | -36.00 LUFS |
| 15% | -16.48 dB | -32.48 LUFS |
| 20% | -13.98 dB | -29.98 LUFS |
