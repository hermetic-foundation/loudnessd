# User guide

## Current status

`loudnessd` is experimental. The daemon normalizes each application stream
independently through transient PipeWire filters. Playback and capture have
separate policy and controller state. A final linked-channel BS.1770 true-peak
limiter prevents normalization gain from clipping without replacing
perceived-loudness control. Its fixed 10 ms lookahead is the processing latency
added by each managed stream.

## Loudness dynamics

Each stream keeps its own 30-second history of momentary 400 ms source-loudness
blocks. The controller runs every 100 ms. Once a full 3-second input reading
is available, playback sizes sustained cuts to that reading. Playback boosts
only when both that reading and the history's 90th percentile (P90) leave room
below the target. Capture and playback without a full input reading use the
history percentile. P90 is a rank threshold: roughly 90% of the observations
are at or below it. An isolated spike need not move it.

A separate audio-path fast cut responds to current momentary loudness without
waiting for the history percentile or the next controller tick. It reduces gain
immediately when needed and holds that cut for 1 second before upward recovery
can begin. The main controller inherits the applied cut, so an older, higher
gain target cannot cause a snapback. The hold is separate from the history
window and percentile.

By default there is no downward gain ramp. Playback releases excess
attenuation at up to 1 dB/s when it has a full input reading. It increases
positive gain at up to 0.2 dB/s, or +1 dB every 5 seconds. Capture uses 0.2 dB/s
for all upward movement by default. The default maximum boost is +6 dB in
both directions. Playback targets -16 LUFS and capture targets -18 LUFS. Silence
gates and maximum cuts remain -50 LUFS / 24 dB for playback and -55 LUFS / 18 dB
for capture. These are generic directional defaults, not per-application
tuning. The final true-peak limiter and its fixed 10 ms lookahead are unchanged
and separate from loudness control.

### What recovery sounds like

The increase is a continuous ramp. With the default rates, recovering from
-6 dB to +6 dB takes at least 36 seconds of playback or 60 seconds of capture
once recovery is permitted. A hold or continuing loud content can extend or
stop recovery. Streams already near the target do not receive +6 dB automatically.

For a game that changes from a loud battle to quiet ambience, louder material
still represented by the history can prevent a positive boost. It does not
hold a deep cut once the sustained playback level no longer needs one.
If loud audio returns, the fast cut can reduce it without waiting for
the next controller tick. Its 400 ms loudness measurement is distinct from the
peak limiter's 10 ms lookahead; neither timing means instantaneous prediction.

A single short burst need not move P90, so it may produce only the fast cut and
its one-second hold, followed by slow recovery. There is no unconditional extra
30-second hold after every burst. The detailed
[design and timelines](../dev/loudness-dynamics.md) explain this distinction.

Configuration changes that leave a stream's settings and enabled policy
unchanged preserve its filter. Necessary filter replacements retain the applied
gain and the remaining fast-cut hold rather than starting from unity. A full
daemon restart is different: DSP gain is not persisted across process restarts.

These digital loudness and peak limits do not guarantee hearing-safe sound
pressure. Device sensitivity, downstream amplification, and listening duration
still matter; keep physical output volume appropriate for your setup.

## Installation

Run the package directly:

```console
nix run github:hermetic-foundation/loudnessd -- --list-streams
```

### Portable systemd user service

The repository includes `systemd/loudnessd.service` for non-NixOS systems.
Distribution packages should install it to `lib/systemd/user/loudnessd.service`
under their package prefix. For a source or Cargo installation, install it for
the current user:

```console
unit=$HOME/.config/systemd/user/loudnessd.service
install -Dm644 systemd/loudnessd.service "$unit"
sed -i "s|/usr/bin/loudnessd|$(command -v loudnessd)|" "$unit"
systemctl --user daemon-reload
systemctl --user enable --now loudnessd.service
```

Distribution packages that install the executable at `/usr/bin/loudnessd` can
ship the unit unchanged. Installations using another prefix must replace that
path during packaging, as the Nix derivation does.

The portable unit runs `loudnessd --daemon` without an explicit config path.
On first start, loudnessd creates the generic configuration at
`$XDG_CONFIG_HOME/loudnessd/config.toml`, or
`$HOME/.config/loudnessd/config.toml` when `XDG_CONFIG_HOME` is unset. It never
overwrites an existing configuration.

The Nix package installs this portable unit under
`$out/lib/systemd/user/loudnessd.service`. NixOS users should use the module
below instead; its generated service supplies the immutable configuration path
directly.

### NixOS module

To install it through NixOS, add the flake input and module:

```nix
{
  inputs.loudnessd = {
    url = "github:hermetic-foundation/loudnessd";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs = { nixpkgs, loudnessd, ... }: {
    nixosConfigurations.example = nixpkgs.lib.nixosSystem {
      modules = [
        loudnessd.nixosModules.default
        {
          services.loudnessd = {
            enable = true;
            settings.playback.targetLufs = -16.0;
            settings.capture.targetLufs = -18.0;
            settings.defaults = {
              playback = true;
              capture = true;
            };
          };
        }
      ];
    };
  };
}
```

The module generates an immutable TOML configuration in the Nix store and
starts `loudnessd` as a systemd user service after PipeWire. It does not write
configuration under the user's home directory. The `settings.playback` and
`settings.capture` option groups independently expose `targetLufs`,
`silenceGateLufs`, `deadbandLu`, `maximumBoostDb`, `maximumCutDb`,
`boostRateDbPerSecond`, `historyWindowSeconds`, `historyPercentile`,
`fastCutHoldSeconds`, and `cutRateDbPerSecond`. Their defaults match the
standalone daemon defaults shown below. `cutRateDbPerSecond` defaults to `null`:
the module omits that TOML key rather than writing a null value. A positive
legacy rate can be set explicitly, but never slows the audio-path fast cut.

The module also enables RTKit and authorizes members of the `audio` group to
request its bounded real-time scheduling. Add the service user to that group:

```nix
users.users.example.extraGroups = [ "audio" ];
```

This matters for lingering systemd user services: they may not belong to a
seated login session, so RTKit's default polkit policy can deny their requests
even when desktop applications are authorized. Without real-time scheduling,
audio filters can miss deadlines and produce dropouts despite low overall CPU
use. The permission covers all processes of trusted group members, not only
loudnessd; RTKit still enforces its priority, runtime, and watchdog limits. Use
`services.loudnessd.realtimeGroup` to choose a dedicated trusted group instead,
or set it to `null` to leave the existing authorization policy unchanged.

For portable installations, ensure the audio processing thread receives
real-time scheduling through your distribution's RTKit or resource-limit
policy. Check the actual thread scheduler, not just a successful-looking
PipeWire log message:

```console
pid=$(systemctl --user show loudnessd --property MainPID --value)
ps -L -p "$pid" -o tid,comm,cls,rtprio
```

The `data-loop` thread should normally show `RR` and a nonzero real-time
priority. A `TS` thread with no real-time priority indicates that authorization
or resource limits need attention. Do not give the entire daemon root access
to work around this.

An existing TOML file can be used instead of generated settings:

```nix
services.loudnessd = {
  enable = true;
  configFile = ./loudnessd.toml;
};
```

When `configFile` is set, it is authoritative and `settings` are not used to
generate the service configuration.

Inspect the service with:

```console
systemctl --user status loudnessd
journalctl --user -u loudnessd
```

The daemon owns transient processing nodes and replacement links. A clean stop
restores ordinary direct routes before removing its filters. Restored direct
routes intentionally remain after the daemon disconnects. If a device move
supersedes a route, the daemon releases the old filter and reconnects to the
new route.

Before cutover, loudnessd writes the original direct endpoints to a private
`$XDG_RUNTIME_DIR/loudnessd-routes.toml` journal. After an unclean exit, the
next service start restores missing direct links before normalization resumes.
The journal is removed after a clean bypass. It contains PipeWire object IDs,
not audio or application data.

## Playback to multiple destinations

When a mono or stereo playback stream feeds several destinations, loudnessd
normalizes it once before the split. A local audio device and a screen-share
destination can both receive the same normalized signal. Loudnessd does not
insert a filter into capture streams with multiple sources on one channel.

Venmic loopback nodes carry screen-share audio. Loudnessd leaves those nodes
direct and skips the final capture filter if every contributor to that share
has already passed through an active playback filter. A mixed or unrecognized
feed keeps its normal capture policy. To normalize the final share capture
separately, set `capture = true` for the receiving application, or use
`loudnessd msg set APPLICATION capture on` with the application identity
reported by `loudnessd msg status`.

## Runtime control

The service exposes a private per-user socket under `$XDG_RUNTIME_DIR`. Inspect
or temporarily change the running policy with:

```console
loudnessd msg status
loudnessd msg status-json
loudnessd msg disable
loudnessd msg enable
loudnessd msg reload
loudnessd msg set application-a playback off
loudnessd msg set application-a capture on
loudnessd msg reset application-a
```

`status-json` reports the same daemon, route, controller, source, output, peak,
gain, and limiter state as structured JSON for soak tests and monitoring tools.
`source_momentary_lufs` reports current 400 ms source loudness. `reference_lufs`
is the history percentile. When provided, `gain_reference_lufs` describes
which loudness the playback decision uses. `requested_gain_db` is the controller's
requested baseline, while `gain_db` is actual audio-path gain, including fast
cuts; `fast_cut_hold_seconds` reports the hold state. Raw 3-second source and
output LUFS remain visible. Monitor convergence uses the effective gain
reference when available and the history percentile otherwise. This measures
convergence to the controller's decision, not whether every passage reaches
the playback target.

It also includes the meter sequence, configured target, and gain-limit state so
monitors can distinguish silence from a stalled audio callback and exclude
target-unreachable streams from convergence scoring, including while their gain
is still slewing toward a configured limit. Streams deliberately left on their
original direct route appear under `skipped_streams` with their node ID,
direction, application identity, and specific reason. The text status prints
the same records as `skipped_stream=...` lines.

Run a bounded soak monitor and optionally retain its raw NDJSON observations:

```console
loudnessd monitor --duration 3600 --interval 1000 --expect-active 2 \
  --output loudnessd-soak.ndjson
```

The final JSON summary reports IPC failures, unhealthy routes, stalled callback
sequences, daemon restarts, active-stream shortfalls, in-progress slew
observations, skipped-stream observations, convergence within 1.5 LU, minimum
and maximum applied gain, boost and cut observation counts, maximum limiter
reduction, and maximum observed post-filter
true peak. It also records expected, minimum, and maximum active stream counts,
the maximum simultaneous skipped stream count, initial, final, and peak resident
memory, memory growth, and average daemon CPU use. CPU accounting remains valid
across a daemon restart because status includes both the process ID and Linux
process start time. The NDJSON contains status measurements and metadata only;
it never contains audio samples.

`disable` bypasses every active stream but leaves the daemon available.
`reload` rereads the original `--config` path. `set` and `reset` are in-memory
overlays and disappear when the daemon restarts.

Export the baseline plus runtime overlays as deterministic TOML:

```console
loudnessd msg export > loudnessd.toml
```

Export never modifies the active baseline. Persist the result explicitly as a
standalone config file or translate it into NixOS module settings.

## Inspecting streams

Open a live view of the PipeWire audio graph:

```console
loudnessd inspect
```

**Devices** lists playback sinks and capture sources with their readable
master volume and mute settings. A sink used as a capture monitor does not
repeat its master control. These rows do not show measured loudness.

**Applications** groups streams by app, even when they use different devices.
`P` marks playback and `C` marks capture. Each stream has one row with its
device when space allows. The route view lists every destination or source.
Each managed row shows the filter's input and output LUFS on the same scale,
with applied gain and limiter reduction in dB between them. The per-app
volume is a control, not another meter.
At 80 columns, `N` is the native stream volume and `U` is loudnessd's
downstream user volume. `G` is applied gain and `L` is limiter reduction.
Unequal native channel volumes appear as a range, such as `N 75-100%`.
The route view shows the individual channel volumes.

The cursor starts on the first application. Use Up and Down to move within
and between the lists. Press `r` for route details and `r` again to return
to the meters. In route details, use Enter to expand a row, Left and Right to
scroll through stages, `d` to show the DSP stages, and `p` to see linked ports.

To compare two measurements, select a managed stream and press `s` to choose
a metric. Press `1` or `2` to pin it from the meter view. Tab opens the
two-minute timeline. Press Space to freeze or resume the display and `q`
or Ctrl+C to quit.

The inspector reads topology and status only. It does not open audio streams,
change volume, or alter links. You can use the route view without a running
loudnessd daemon. PipeWire links do not provide audio levels, so unmanaged
streams, shared mixes, and boundaries without a meter remain unmetered.
Loudnessd's output meter is before its downstream per-app volume control.
A native playback volume still acts before loudnessd's input meter. The timeline
aligns readings by their observation time, not by audio sample, and leaves
gaps when no fresh reading arrives. Outside Nix, install PipeWire's
`pw-dump` on `PATH`.

Processed digital silence is distinct from a stale callback and from an
unmetered route. `meter status missing` means the route includes a loudnessd
filter, but the inspector has no matching status for that stream.
Older daemons can supply live meter values, but only daemons
that report stream and filter serials can supply pinnable history.

List application playback and capture streams without changing the PipeWire
graph:

```console
loudnessd --list-streams
```

The output includes direction, PipeWire node ID, application identity, process
name, and media name when PipeWire provides them.

## Dry-run controller

The development protocol accepts one observation per line:

```text
DOMAIN APPLICATION_ID STREAM_ID LUFS ELAPSED_MILLISECONDS
```

For example:

```console
printf 'playback application-a stream-1 -24 1000\ncapture application-b stream-2 -24 1000\n' | loudnessd
```

## Configuration

Pass a TOML policy with `--config PATH`. Playback and capture can be controlled
independently at both the default and application level:

```toml
[playback]
target_lufs = -16.0
silence_gate_lufs = -50.0
deadband_lu = 0.75
maximum_boost_db = 6.0
maximum_cut_db = 24.0
boost_rate_db_per_second = 0.2
history_window_seconds = 30.0
history_percentile = 90.0
fast_cut_hold_seconds = 1.0

[capture]
target_lufs = -18.0
silence_gate_lufs = -55.0
deadband_lu = 1.0
maximum_boost_db = 6.0
maximum_cut_db = 18.0
boost_rate_db_per_second = 0.2
history_window_seconds = 30.0
history_percentile = 90.0
fast_cut_hold_seconds = 1.0

[defaults]
playback = true
capture = true

[applications."application-a"]
capture = false

[applications."application-b"]
playback = false
capture = true
```

The `[playback]` and `[capture]` controller sections are optional; omitted
values inherit the built-in directional defaults. An omitted application
direction inherits from `[defaults]`. Matching prefers PipeWire's
`application.id`, then process binary, then application name. Streams without
those properties receive a node-scoped fallback identity.

`history_window_seconds` must be greater than zero and at most 300 seconds;
`history_percentile` must be in `(0, 100]`; `fast_cut_hold_seconds` must be
non-negative. All numeric controller values must be finite. The NixOS module
checks these ranges when generating configuration, and the daemon validates
the TOML values, including finiteness.

Omit `cut_rate_db_per_second` for immediate downward controller changes. An
existing positive value, for example `cut_rate_db_per_second = 3.0`, remains an
optional legacy main-controller ramp. Remove that key from an existing config
to select the default immediate behavior. The audio-path fast cut is always
immediate, even with an explicit legacy rate. TOML has no null value; do not
write `cut_rate_db_per_second = null`.

For a standalone installation, starting `loudnessd --daemon` without
`--config` uses `$XDG_CONFIG_HOME/loudnessd/config.toml`, falling back to
`$HOME/.config/loudnessd/config.toml`. The daemon creates a generic starter
configuration there when the file is absent and never overwrites an existing
file. Stream listing and dry-run modes do not create configuration files.

Supplying `--config PATH` makes that file authoritative and read-only from
loudnessd's perspective. This is how the NixOS module passes either its
generated Nix-store configuration or `services.loudnessd.configFile`.

## Limitations

- Only application streams with unambiguous, channel-labelled routes are
  normalized; unsupported topology is left untouched and its reason remains
  visible through `loudnessd msg status` and `status-json` while the stream
  exists.
- Application metadata varies between software, so inspect `--list-streams`
  before relying on a per-application override.
- Native Chromium and PipeWire playback and capture clients have been validated
  on a multi-monitor NixOS desktop. Skyrim playback under Wine has also been
  validated using the `TESV: Skyrim` identity reported by `--list-streams`.
  These are compatibility observations, not special-case integrations.
- The current release supports PipeWire's negotiated planar floating-point DSP
  buffers. The filter follows the graph sample rate at runtime.
