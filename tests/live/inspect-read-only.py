#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Exercise the inspector in a PTY on a disposable PipeWire graph."""

import array
from contextlib import ExitStack
import errno
import fcntl
import json
import math
import os
from pathlib import Path
import pty
import re
import select
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time

import pyte


def wait_for(read, ready, label, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = read()
        if ready(value):
            return value
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {label}")


def stop(process):
    if process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=3)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=3)


def inspect_terminal(binary, start, check_graph, managed):
    with ExitStack() as stack:
        master, slave = pty.openpty()
        for fd in (master, slave):
            stack.callback(os.close, fd)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 45, 160, 0, 0))
        initial_terminal = termios.tcgetattr(slave)
        process = start([binary, "inspect"], stdin=slave, stdout=slave, stderr=slave)
        stack.callback(stop, process)
        transcript = bytearray()
        screen = pyte.Screen(160, 45)
        terminal = pyte.ByteStream(screen)

        def read_screen():
            if select.select([master], [], [], 0.25)[0]:
                try:
                    chunk = os.read(master, 65536)
                    transcript.extend(chunk)
                    terminal.feed(chunk)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
            if process.poll() is not None:
                raise AssertionError(f"inspect exited early: {transcript[-4000:]!r}")
            return "\n".join(screen.display).lower()

        def meters_ready(frame):
            levels = []
            for label in ("inspect-alpha", "inspect-beta", "inspect-recorder"):
                row = next((line for line in frame.splitlines() if label in line), "")
                reading = re.search(r"in (-[0-9]+\.[0-9]) lufs ", row)
                if reading is None or "out -" not in row or "lim " not in row:
                    return False
                levels.append(reading[1])
            return len(set(levels)) == 3 and "mix unmetered" in frame

        try:
            wait_for(
                read_screen,
                lambda screen: all(
                    label in screen
                    for label in (
                        "devices", "applications",
                        "inspect-alpha", "inspect-beta", "inspect-gamma",
                        "inspect-sink", "inspect-recorder",
                    )
                ),
                "device and application sections with playback and capture on screen",
            )
            if managed:
                wait_for(
                    read_screen, meters_ready,
                    "distinct playback and capture levels in the default view",
                )
                os.write(master, b"r")
                wait_for(
                    read_screen, lambda frame: "·  routes  ·" in frame.splitlines()[0],
                    "full routing view",
                )
                os.write(master, b"r")
                wait_for(read_screen, meters_ready, "return to application meters")
                os.write(master, b"1s2\t")
                wait_for(
                    read_screen,
                    lambda screen: all(
                        re.search(color + rb"[\xa0-\xa3][\x80-\xbf]", transcript)
                        for color in (rb"\x1b\[38;5;6;49m\xe2", rb"\x1b\[38;5;3;49m\xe2")
                    ),
                    "two pinned metrics on the same timeline",
                )
            check_graph()
            os.write(master, b"q" if managed else b"\x03")
            assert process.wait(timeout=6) == 0
            assert termios.tcgetattr(slave) == initial_terminal, "terminal mode not restored"
        except (AssertionError, subprocess.TimeoutExpired):
            print("\n".join(screen.display), file=sys.stderr)
            raise


def main(binary, daemon_binary):
    with tempfile.TemporaryDirectory(prefix="loudnessd-inspect-") as path, ExitStack() as stack:
        root = Path(path)
        env = dict(
            os.environ, PIPEWIRE_RUNTIME_DIR=path, PIPEWIRE_REMOTE="pipewire-0",
            XDG_RUNTIME_DIR=path, XDG_CONFIG_HOME=str(root / "config"),
            XDG_STATE_HOME=str(root / "state"), XDG_CACHE_HOME=str(root / "cache"),
            TERM="xterm-256color",
        )
        env.pop("NO_COLOR", None)
        env.pop("PIPEWIRE_CORE", None)
        processes = []

        def start(args, **kwargs):
            if "stdout" not in kwargs:
                log = stack.enter_context(open(root / f"process-{len(processes)}.log", "wb"))
                kwargs.update(stdout=log, stderr=log)
            process = subprocess.Popen(args, env=env, **kwargs)
            processes.append(process)
            stack.callback(stop, process)
            return process

        def run(*args):
            return subprocess.check_output(args, env=env, timeout=5)

        def dump():
            return json.loads(run("pw-dump"))

        def audio_state():
            graph = dump()
            nodes = {
                item["id"]: item["info"].get("params", {}).get("Props", [])
                for item in graph
                if item["type"] == "PipeWire:Interface:Node"
            }
            links = {
                (item["id"], item["info"]["output-port-id"], item["info"]["input-port-id"])
                for item in graph
                if item["type"] == "PipeWire:Interface:Link"
            }
            return nodes, links

        def status():
            try:
                return json.loads(run(binary, "msg", "status-json"))["streams"]
            except subprocess.CalledProcessError:
                return []

        start(["pipewire"])
        wait_for(lambda: (root / "pipewire-0").is_socket(), bool, "private socket")
        start(["wireplumber", "--profile", "policy"])
        time.sleep(1)
        run(
            "pw-cli", "create-node", "adapter",
            "{ factory.name=support.null-audio-sink node.name=inspect-sink "
            "node.description=inspect-sink media.class=Audio/Sink object.linger=true "
            "node.always-process=true audio.position=[ FL FR ] }",
        )
        assert all(
            item.get("info", {}).get("props", {}).get("device.api") not in ("alsa", "bluez5")
            for item in dump()
        ), "private graph unexpectedly includes hardware"

        def start_tone(name, frequency, amplitude):
            process = start([
                "pw-cat", "--playback", "--raw", "--format", "f32", "--rate", "48000",
                "--channels", "2", "--target", "inspect-sink", "--properties",
                f"application.id={name} application.name={name}", "-",
            ], stdin=subprocess.PIPE)
            samples = array.array("f", (
                amplitude * math.sin(2 * math.pi * frequency * index / 48000)
                for index in range(4800) for _ in range(2)
            )).tobytes()
            silent_samples = bytes(len(samples))
            silence = threading.Event()

            def feed():
                try:
                    with process.stdin as pipe:
                        while process.poll() is None:
                            pipe.write(silent_samples if silence.is_set() else samples)
                            pipe.flush()
                except BrokenPipeError:
                    pass

            thread = threading.Thread(target=feed, daemon=True)
            thread.start()
            stack.callback(thread.join, 1)
            stack.callback(stop, process)
            return silence

        silence_alpha = start_tone("inspect-alpha", 440, 0.025)
        start_tone("inspect-beta", 550, 0.1)
        start_tone("inspect-gamma", 660, 0.10)
        start([
            "pw-cat", "--record", "--raw", "--format", "f32", "--rate", "48000",
            "--channels", "2", "--target", "0", "--properties",
            "application.id=inspect-recorder application.name=inspect-recorder", "-",
        ], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        def node_ids():
            return {
                (item["info"]["props"].get("application.id") or
                 item["info"]["props"].get("node.name")): item["id"]
                for item in dump()
                if item["type"] == "PipeWire:Interface:Node"
            }

        names = {"inspect-sink", "inspect-alpha", "inspect-beta", "inspect-gamma", "inspect-recorder"}
        ids = wait_for(node_ids, names.issubset, "test endpoints and streams")
        for channel in ("0", "1"):
            run(
                "pw-cli", "create-link", str(ids["inspect-sink"]), channel,
                str(ids["inspect-recorder"]), channel, "{ object.linger=true }",
            )

        cfg = root / "loudnessd.toml"
        cfg.write_text('[applications.inspect-gamma]\nplayback = false\n')
        daemon = start([daemon_binary, "--daemon", "--config", str(cfg)])
        wait_for(lambda: (root / "loudnessd.sock").is_socket(), bool, "daemon socket")
        def daemon_status():
            if daemon.poll() is not None:
                logs = "\n".join(
                    log.read_text(errors="replace")[-3000:]
                    for log in sorted(root.glob("process-*.log"))
                )
                raise AssertionError(f"private daemon exited ({daemon.returncode}):\n{logs}")
            return status()

        wait_for(
            daemon_status, lambda streams: sorted(
                s["domain"] for s in streams
                if s["route"] == "healthy" and s["source_lufs"] is not None
            ) == ["capture", "playback", "playback"], "healthy capture and playback meters",
        )
        assert any(
            item["info"]["output-node-id"] == ids["inspect-gamma"]
            and item["info"]["input-node-id"] == ids["inspect-sink"]
            for item in dump()
            if item["type"] == "PipeWire:Interface:Link"
        ), "disabled stream does not feed the shared playback sink directly"

        def verify(managed):
            baseline = audio_state()

            def check():
                assert audio_state() == baseline, "inspect changed PipeWire nodes, links or controls"

            inspect_terminal(binary, start, check, managed)
            check()

        verify(managed=True)

        def alpha():
            return next(s for s in daemon_status() if s["node_id"] == ids["inspect-alpha"])

        info_by_id = {
            item["id"]: item["info"]["props"]
            for item in dump()
            if item["type"] == "PipeWire:Interface:Node"
        }
        signal = alpha()
        if signal.get("audio_observation") is not None:
            assert signal["node_serial"] == int(info_by_id[signal["node_id"]]["object.serial"])
            assert signal["filter_node_serial"] == int(
                info_by_id[signal["filter_node_id"]]["object.serial"]
            )
            silence_alpha.set()
            silence = wait_for(
                alpha,
                lambda stream: stream["audio_observation"]["state"] == "silent"
                and stream["audio_observation"]["sequence"] > signal["audio_observation"]["sequence"],
                "processed zero samples with a fresh callback",
            )
            silence_alpha.clear()
            wait_for(
                alpha,
                lambda stream: stream["audio_observation"]["state"] == "signal"
                and stream["audio_observation"]["sequence"] > silence["audio_observation"]["sequence"],
                "signal after processed silence",
            )
        stop(daemon)
        wait_for(audio_state, lambda state: len(state[1]) >= 8, "restored direct links")
        verify(managed=False)
        print("PASS: live routes with and without daemon; q and Ctrl+C restore terminal; audio graph unchanged")


if __name__ == "__main__":
    if len(sys.argv) not in (2, 3):
        sys.exit("usage: dbus-run-session -- python3 inspect-read-only.py INSPECTOR [DAEMON]")
    inspector, *daemon = [str(Path(path).resolve()) for path in sys.argv[1:]]
    main(inspector, daemon[0] if daemon else inspector)
