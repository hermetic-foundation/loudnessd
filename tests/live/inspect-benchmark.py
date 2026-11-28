#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Linux release benchmark. Requires PipeWire tools, WirePlumber, dbus-run-session
and Python with pyte (terminal emulator). Run with a release binary:

    python3 inspect-benchmark.py ./target/release/loudnessd > results.json

Each repetition compares the same continuously running synthetic graph with and
without the inspector. Duration is the minimum steady sampling window in seconds.
"""

import argparse
from contextlib import ExitStack
import fcntl
import json
import math
import os
from pathlib import Path
import pty
import re
import runpy
import select
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time

import pyte

fixture = runpy.run_path(str(Path(__file__).with_name("inspect-read-only.py")))
stop = fixture["stop"]
wait_for = fixture["wait_for"]
now = time.monotonic
RATE = 48000
SINK = "bench-sink"
SOURCE = "bench-tone"


def summary(samples):
    if not samples:
        return {"n": 0}
    values = sorted(samples)
    return dict(n=len(values), median=statistics.median(values),
                p95=values[math.ceil(len(values) * .95) - 1],
                min=values[0], max=values[-1])


def configure(root, names, quantum):
    conf = root / "config/pipewire/pipewire.conf.d"
    conf.mkdir(parents=True)
    loops = []
    for name in names:
        loops.append(f"""{{
            name = libpipewire-module-loopback
            args = {{
                audio.position = [ FL FR ]
                capture.props = {{ node.name = transport-{name}
                    media.class = Stream/Input/Audio/Internal
                    target.object = {SOURCE} node.passive = true }}
                playback.props = {{ node.name = {name} application.id = {name}
                    application.name = {name} media.class = Stream/Output/Audio
                    target.object = {SINK} node.passive = false }}
            }}
        }}""")
    (conf / "benchmark.conf").write_text(
        "context.spa-libs = { audiotestsrc = audiotestsrc/libspa-audiotestsrc }\n"
        f"context.properties = {{ default.clock.rate = 48000 default.clock.quantum = {quantum} "
        f"default.clock.min-quantum = {quantum} default.clock.max-quantum = {quantum} "
        "default.clock.allowed-rates = [ 48000 ] }\ncontext.modules = [\n"
        + "\n".join(loops) + "\n]\n")
    daemon_config = root / "loudnessd.toml"
    daemon_config.write_text('[defaults]\nplayback = true\ncapture = false\n'
                             '[playback]\ntarget_lufs = -30.0\n')
    return daemon_config


def audio_state(graph):
    result = {}
    for item in graph:
        kind = item["type"].split(":")[-1]
        info = item.get("info") or {}
        props = info.get("props", {})
        if props.get("device.api") in ("alsa", "bluez5"):
            raise RuntimeError("hardware in private graph")
        if kind == "Node":
            result[item["id"]] = (kind, props.get("object.serial"), props.get("node.name"),
                                  props.get("target.object"), info.get("params", {}).get("Props"))
        elif kind == "Link":
            result[item["id"]] = (kind, props.get("object.serial"), info["output-port-id"],
                                  info["input-port-id"])
    return result


class Capture:
    """Sample complete blocks from the synthetic monitor without blocking the writer."""
    BLOCK_BYTES = 1024 * 2 * 4

    def __init__(self, recording):
        self.fd = recording.fileno()
        self.blocks = self.silent = 0

    def sample(self):
        stamp = now()
        complete = os.fstat(self.fd).st_size // self.BLOCK_BYTES
        while self.blocks < complete:
            count = min(128, complete - self.blocks) * self.BLOCK_BYTES
            chunk = os.pread(self.fd, count, self.blocks * self.BLOCK_BYTES)
            if len(chunk) != count:
                raise RuntimeError("short read of completed synthetic audio blocks")
            self.silent += sum(
                chunk.count(0, offset, offset + self.BLOCK_BYTES) == self.BLOCK_BYTES
                for offset in range(0, count, self.BLOCK_BYTES)
            )
            self.blocks += count // self.BLOCK_BYTES
        return stamp, self.blocks, self.silent


class Profiler:
    """Keep one profiler client, including across startup/quit and control probes."""
    def __init__(self, pipe):
        self.frames = []
        self.lock = threading.Lock()
        self.failure = None

        def read():
            frame = None
            try:
                for line in pipe:
                    fields = line.split()
                    if fields[:2] == [b"S", b"ID"]:
                        with self.lock:
                            if frame is not None:
                                self.frames.append((stamp, frame))
                        stamp, frame = now(), {}
                    elif frame is not None and fields[:1] == [b"R"]:
                        frame[int(fields[1])] = int(fields[8])
            except (ValueError, IndexError) as err:
                self.failure = str(err)

        self.thread = threading.Thread(target=read, daemon=True)
        self.thread.start()

    def since(self, index):
        if self.failure:
            raise RuntimeError(f"pw-top row parse failed: {self.failure}")
        with self.lock:
            return self.frames[index:]


def counters(pid):
    # /proc/PID/stat fields 14..17 include reaped child ticks (including
    # pw-dump, even when its entire lifetime falls between RSS samples).
    fields = (Path("/proc") / str(pid) / "stat").read_text().rsplit(")", 1)[1].split()
    return sum(map(int, fields[11:13])), sum(map(int, fields[13:15])), int(fields[21])


def resources(pid):
    ticks, waited, rss = counters(pid)
    children = set()
    for path in Path(f"/proc/{pid}/task").glob("*/children"):
        try:
            children.update(map(int, path.read_text().split()))
        except ProcessLookupError:
            pass
        except FileNotFoundError:
            pass
    dump_rss = []
    for child in children:
        try:
            if Path(f"/proc/{child}/comm").read_text().strip() == "pw-dump":
                dump_rss.append(counters(child)[2])
        except (FileNotFoundError, ProcessLookupError):
            pass
    page_kib = os.sysconf("SC_PAGE_SIZE") // 1024
    return ticks, waited, rss * page_kib, sum(dump_rss) * page_kib if dump_rss else None


class Terminal:
    def __init__(self, stack, start, binary, runtime):
        self.screen = pyte.Screen(220, 48)
        self.stream = pyte.ByteStream(self.screen)
        self.fd, slave = pty.openpty()
        stack.callback(os.close, self.fd)
        stack.callback(os.close, slave)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 48, 220, 0, 0))
        self.started = now()
        self.process = start([binary, "inspect"], stdin=slave, stdout=slave, stderr=slave,
                             runtime=runtime)
        stack.callback(stop, self.process)

    def read(self, timeout, render=True):
        if self.process.poll() is not None:
            raise RuntimeError(f"inspect exited {self.process.returncode}")
        if select.select([self.fd], [], [], timeout)[0]:
            chunk = os.read(self.fd, 65536)
            if render:
                self.stream.feed(chunk)
            return True
        return False

    def until(self, predicate, label, started):
        while now() - started < 10:
            if self.read(.1) and predicate(self.screen.display):
                return now()
        raise RuntimeError(f"timeout waiting for {label}: " + "\n".join(self.screen.display).strip())


class StatusProbe:
    def __init__(self, stack, root, node):
        self.runtime = root / "inspect-status"
        self.runtime.mkdir()
        self.lock = threading.Lock()
        self.expected = self.delivered = None
        self.error = None
        source = root / "loudnessd.sock"
        listener = stack.enter_context(socket.socket(socket.AF_UNIX))
        listener.bind(str(self.runtime / source.name))
        listener.listen()
        listener.settimeout(.1)
        stopped = threading.Event()

        def relay():
            while not stopped.is_set():
                try:
                    client, _ = listener.accept()
                except TimeoutError:
                    continue
                try:
                    with client, socket.socket(socket.AF_UNIX) as daemon:
                        client.settimeout(1)
                        with client.makefile("rb") as stream:
                            command = stream.read()
                        daemon.settimeout(1)
                        daemon.connect(str(source))
                        daemon.sendall(command)
                        daemon.shutdown(socket.SHUT_WR)
                        with daemon.makefile("rb") as stream:
                            response = stream.read()
                        with self.lock:
                            delivered = None
                            if self.expected is not None and self.delivered is None:
                                rows = json.loads(response)["streams"]
                                if any(row["node_id"] == node and row["user_volume"] is not None
                                       and abs(row["user_volume"] - self.expected) < .001
                                       for row in rows):
                                    delivered = now()
                            client.sendall(response)
                            if delivered is not None:
                                self.delivered = delivered
                except (BrokenPipeError, ConnectionResetError, TimeoutError):
                    continue
                except Exception as error:
                    self.error = error
                    return

        thread = threading.Thread(target=relay, daemon=True)
        thread.start()
        stack.callback(thread.join, 3)
        stack.callback(stopped.set)

    def expect(self, level):
        with self.lock:
            self.expected = level / 100
            self.delivered = None

    def received_at(self):
        with self.lock:
            if self.error or self.delivered is None:
                raise RuntimeError(f"status response was not observed: {self.error}")
            return self.delivered


def trial(args, count, report, root, stack):
    # Allow-list avoids inheriting PipeWire config/socket overrides, loudnessd
    # test sockets, and system or session-manager settings from the caller.
    env = dict(PATH=os.environ["PATH"], HOME=str(root), LANG="C.UTF-8", TERM="xterm-256color",
               XDG_RUNTIME_DIR=str(root), PIPEWIRE_RUNTIME_DIR=str(root), PIPEWIRE_REMOTE="pipewire-0",
               XDG_CONFIG_HOME=str(root / "config"), XDG_STATE_HOME=str(root / "state"),
               XDG_CACHE_HOME=str(root / "cache"), DBUS_SESSION_BUS_ADDRESS=os.environ["DBUS_SESSION_BUS_ADDRESS"])
    def run(*cmd):
        return subprocess.check_output(cmd, env=env, text=True, timeout=6)

    log = stack.enter_context((root / "process.log").open("wb"))

    def start(cmd, runtime=None, **kwargs):
        kwargs.setdefault("stderr", log)
        kwargs.setdefault("stdout", log)
        process_env = env if runtime is None else dict(env, XDG_RUNTIME_DIR=str(runtime))
        p = subprocess.Popen(cmd, env=process_env, **kwargs)
        stack.callback(stop, p)
        return p

    names = [f"bench-{i:02d}" for i in range(count)]
    config = configure(root, names, args.quantum)
    start(["pipewire"])
    wait_for(lambda: (root / "pipewire-0").is_socket(), bool, "private PipeWire socket")
    start(["wireplumber", "--profile", "policy"])
    run("pw-cli", "create-node", "adapter",
        f"{{ factory.name=support.null-audio-sink node.name={SINK} media.class=Audio/Sink "
        "object.linger=true node.always-process=true audio.position=[ FL FR ] }")
    run("pw-cli", "create-node", "adapter",
        f"{{ factory.name=audiotestsrc node.name={SOURCE} media.class=Audio/Source "
        "object.linger=true node.always-process=true audio.position=[ FL FR ] "
        "node.param.Props={ live=false waveType=0 frequency=375.0 volume=0.02 } }")
    def graph():
        return json.loads(run("pw-dump"))

    audio_state(graph())
    # An unlinked RAM-backed file cannot fill up like a pipe while the harness
    # is descheduled. No recorded samples survive the test.
    recording = stack.enter_context(tempfile.TemporaryFile(dir="/dev/shm"))
    start(["pw-cat", "--record", "--raw", "--rate", "48000", "--channels", "2",
           "--format", "f32", "--target", SINK, "--properties",
           "stream.capture.sink=true node.name=bench-monitor", "-"], stdout=recording)
    capture = Capture(recording)
    daemon = start([args.daemon, "--daemon", "--config", str(config)])
    wait_for(lambda: (root / "loudnessd.sock").is_socket(), bool, "private daemon socket")

    def streams():
        return json.loads(run(args.daemon, "msg", "status-json"))["streams"]

    def healthy(rows):
        return (len(rows) == count and all(s["route"] == "healthy" and s["source_lufs"] is not None
                                           and s["output_lufs"] is not None for s in rows))
    rows = wait_for(streams, healthy, "healthy playback meters", timeout=45)
    initial_graph = graph()
    nodes = {x["info"]["props"].get("node.name"): x["id"] for x in initial_graph
             if x["type"].endswith(":Node")}
    report["node_names"] = {
        x["id"]: x["info"]["props"].get("node.name")
        for x in initial_graph if x["type"].endswith(":Node")
    }
    node = nodes[names[0]]
    probe = StatusProbe(stack, root, node)
    required = {nodes[name] for name in names + [SINK, SOURCE, "bench-monitor"]}
    required.update(nodes["transport-" + name] for name in names)
    required.update(s["filter_node_id"] for s in rows)
    assert any(x["type"].endswith(":Link") and x["info"]["output-node-id"] == nodes[SINK]
               and x["info"]["input-node-id"] == nodes["bench-monitor"] for x in initial_graph)
    def volume(percent):
        if run(args.daemon, "msg", "volume", str(node), str(percent / 100)).strip() != "ok":
            raise RuntimeError("private volume stimulus rejected")

    volume(73)
    time.sleep(3)
    baseline = audio_state(graph())

    def controls():
        return {s["node_id"]: (s["user_volume"], s["user_muted"]) for s in streams()}

    baseline_controls = controls()
    if baseline_controls[node][0] is None or abs(baseline_controls[node][0] - .73) > .001:
        raise RuntimeError("private control stimulus failed to initialize")
    errors = report["errors"]

    def check_graph(phase):
        current = audio_state(graph())
        ids = sorted(i for i in baseline.keys() | current.keys() if baseline.get(i) != current.get(i))
        if ids:
            errors.append(f"{phase}: changed nodes/links/controls {ids}")
        if not healthy(streams()):
            errors.append(f"{phase}: unhealthy or missing stream")
        same_controls = controls() == baseline_controls
        if not same_controls:
            errors.append(f"{phase}: daemon user controls changed")
        return not ids and same_controls

    top = start(["stdbuf", "-oL", "pw-top", "-b"], stdout=subprocess.PIPE)
    profiler = Profiler(top.stdout)
    stack.callback(top.stdout.close)
    stack.callback(profiler.thread.join, 2)
    stack.callback(stop, top)
    warm = wait_for(lambda: profiler.since(0), lambda samples: any(required <= f.keys()
                    for _, f in samples), "all running profiler nodes", timeout=12)
    # Capture initial absolute counters as soon as all fixture nodes appear.
    first = next(i for i, (_, f) in enumerate(warm) if required <= f.keys())
    previous = warm[first][1]
    report["initial_running_err"] = previous
    cursor = first + 1

    def interval(result, terminal=None):
        nonlocal previous, cursor
        result["load_before"] = os.getloadavg()
        start_t, blocks, silent = capture.sample()
        daemon_first = counters(daemon.pid)
        initial = resources(terminal.process.pid) if terminal else None
        rss, child, combined = [], [], []
        # Two extra profiler ticks cover one-second publication and completion
        # of the current frame. Record its original header time for attribution.
        deadline = start_t + args.duration + 2
        while now() < deadline:
            if top.poll() is not None:
                raise RuntimeError(f"pw-top exited {top.returncode}")
            if terminal:
                _, _, resident, dump = resources(terminal.process.pid)
                rss.append(resident)
                combined.append(resident + (dump or 0))
                if dump is not None:
                    child.append(dump)
                terminal.read(.05, render=False)
            else:
                time.sleep(.05)
        ended, final_blocks, final_silent = capture.sample()
        result["load_after"] = os.getloadavg()
        elapsed = ended - start_t
        cpu_scale = 100 / os.sysconf("SC_CLK_TCK") / elapsed
        result["daemon_cpu_pct"] = (counters(daemon.pid)[0] - daemon_first[0]) * cpu_scale
        result["daemon_end_rss_kib"] = counters(daemon.pid)[2] * os.sysconf("SC_PAGE_SIZE") // 1024
        if terminal:
            ticks, waited, _, _ = resources(terminal.process.pid)
            result.update(cpu_pct=(ticks-initial[0])*cpu_scale,
                          reaped_child_cpu_pct=(waited-initial[1])*cpu_scale,
                          rss_kib=summary(rss), pw_dump_rss_kib=summary(child),
                          sampled_tree_peak_kib=max(combined))
        frames = profiler.since(cursor)
        cursor += len(frames)
        result.update(seconds=elapsed, capture_frames=(final_blocks-blocks)*1024,
                      silent_1024_frame_blocks=final_silent-silent, profiler_frames=sum(t >= start_t for t, _ in frames),
                      err_deltas=[])
        if abs(result["capture_frames"] / RATE - elapsed) > max(.15, elapsed * .03) or final_silent != silent:
            errors.append(f"{result['phase']}: synthetic capture discontinuity")
        phase_frames = [(stamp, frame) for stamp, frame in frames if start_t <= stamp <= ended]
        if len(phase_frames) < 2:
            errors.append("insufficient profiler frames")
        for stamp, frame in frames:
            missing = sorted(required - frame.keys())
            if missing:
                errors.append(f"{result['phase']}: missing running profiler nodes {missing}")
            delta = {i: v-previous[i] for i, v in frame.items() if i in previous and v != previous[i]}
            transition = not phase_frames or stamp <= phase_frames[0][0] or stamp > ended
            result["err_deltas"].append({"offset_sec": round(stamp-start_t, 3),
                                         "changes": delta, "transition": transition})
            if delta:
                scope = "between measurement windows" if transition else result["phase"]
                errors.append(f"{scope}: running ERR changed {delta}")
            previous = frame

    for i in range(args.repetitions):
        for active in ([False, True] if i % 2 == 0 else [True, False]):
            result = dict(repetition=i+1, phase="inspector_on" if active else "inspector_off")
            report["intervals"].append(result)
            result["before_graph_ok"] = check_graph("before")
            if active:
                with ExitStack() as pane:
                    terminal = Terminal(pane, start, args.binary, probe.runtime)
                    meter = re.compile(r"\b(bench-\d+)\b.*\bIn -?\d+\.\d.*\bOut -?\d+\.\d")
                    ready = terminal.until(
                        lambda screen: {m[1] for line in screen if (m := meter.search(line))} == set(names),
                        "every rendered meter row", terminal.started)
                    result["startup_ms"] = (ready - terminal.started) * 1000
                    for level in (31, 73):
                        probe.expect(level)
                        began = now()
                        volume(level)
                        needle = re.compile(rf"\bbench-00\b.*(?:User |→U\s*){level}%")
                        visible = terminal.until(lambda lines: any(needle.search(s) for s in lines),
                                                 f"bench-00 User {level}%", began)
                        result.setdefault("update_ms", []).append((visible - began) * 1000)
                        result.setdefault("status_to_visible_ms", []).append(
                            (visible - probe.received_at()) * 1000)
                    result["during_graph_ok"] = check_graph("during")
                    interval(result, terminal)
                    os.write(terminal.fd, b"q")
                    if terminal.process.wait(timeout=5):
                        raise RuntimeError("inspector quit failed")
            else:
                interval(result)
            result["after_graph_ok"] = check_graph("after")

    ended_at = now()
    tail = wait_for(lambda: profiler.since(cursor), lambda seq: any(t >= ended_at for t, _ in seq),
                    "post-trial profiler frame")
    report["post_trial_err_deltas"] = []
    for _, frame in tail:
        changed = {i: v-previous[i] for i, v in frame.items() if i in previous and v != previous[i]}
        report["post_trial_err_deltas"].append(changed)
        if changed or not required <= frame.keys():
            errors.append(f"post-trial running ERR or coverage changed: {changed}")
        previous = frame


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("daemon", type=Path, nargs="?")
    parser.add_argument("--duration", type=int, choices=range(1, 61), metavar="1..60", default=3)
    parser.add_argument("--repetitions", type=int, choices=range(1, 21), metavar="1..20", default=5)
    parser.add_argument("--quantum", type=int, choices=(256, 512, 1024, 2048, 4096), default=1024)
    args = parser.parse_args()
    args.binary = str(args.binary.resolve(strict=True))
    args.daemon = str(args.daemon.resolve(strict=True)) if args.daemon else args.binary
    report = {"binary": args.binary, "daemon": args.daemon, "duration": args.duration,
              "repetitions": args.repetitions, "quantum_frames": args.quantum, "trials": [],
              "available_logical_cpus": len(os.sched_getaffinity(0)),
              "initial_load": os.getloadavg(),
              "method": "Launch/command and relayed status-to-visible latencies include PTY decoding. "
                        "CPU is percent of one core and excludes the test status relay. "
                        "Child CPU uses waited-child ticks. Sampled RSS can miss short-lived pw-dump, "
                        "and summed RSS double-counts shared pages. Capture checks frame throughput and "
                        "whole zero blocks, not bit-perfect audio. First in-window profiler frame is the "
                        "phase-local ERR baseline. Deltas before or at it are marked transition. Initial "
                        "absolute ERR includes graph construction."}
    for count in (4, 20):
        trial_report = dict(streams=count, intervals=[], errors=[])
        report["trials"].append(trial_report)
        with tempfile.TemporaryDirectory(prefix="inspect-bench-") as tmp, ExitStack() as stack:
            try:
                trial(args, count, trial_report, Path(tmp), stack)
            except Exception as error:
                trial_report["errors"].append(f"{type(error).__name__}: {error}")
                log = Path(tmp) / "process.log"
                if log.exists():
                    with log.open("rb") as source:
                        source.seek(max(0, log.stat().st_size - 4000))
                        trial_report["log_tail"] = source.read().decode(errors="replace")
        data = trial_report["intervals"]
        trial_report["initial_err_nonzero"] = {
            node: err for node, err in trial_report.get("initial_running_err", {}).items() if err
        }
        trial_report["by_phase"] = {
            phase: {key: summary([r[key] for r in data if r["phase"] == phase and key in r])
                    for key in keys}
            for phase, keys in [
                ("inspector_off", ("daemon_cpu_pct", "daemon_end_rss_kib")),
                ("inspector_on", ("daemon_cpu_pct", "daemon_end_rss_kib", "cpu_pct",
                                  "reaped_child_cpu_pct", "sampled_tree_peak_kib"))]
        }
        trial_report["startup_ms"] = summary([r["startup_ms"] for r in data if "startup_ms" in r])
        trial_report["update_ms"] = summary([t for r in data for t in r.get("update_ms", [])])
        trial_report["status_to_visible_ms"] = summary(
            [t for r in data for t in r.get("status_to_visible_ms", [])])
    print(json.dumps(report, indent=2))
    return int(any(t["errors"] for t in report["trials"]))


if __name__ == "__main__":
    # Isolate D-Bus even if invoked directly from a desktop shell.
    if sys.argv[1:2] != ["--private-session"]:
        os.execvp("dbus-run-session", ["dbus-run-session", "--", sys.executable,
                                      __file__, "--private-session", *sys.argv[1:]])
    del sys.argv[1]
    sys.exit(main())
