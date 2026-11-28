#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Check sustained playback attenuation on a disposable PipeWire graph."""

import array
from contextlib import ExitStack
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time


def tone(amplitude):
    return array.array("f", (
        amplitude * math.sin(2 * math.pi * 1000 * index / 48000)
        for index in range(4800) for _ in range(2)
    )).tobytes()


def stop(process):
    if process.poll() is None:
        process.terminate()
    try:
        process.wait(timeout=3)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=3)


def wait_for(read, ready, label, timeout=10):
    deadline = time.monotonic() + timeout
    value = None
    while time.monotonic() < deadline:
        value = read()
        if ready(value):
            return value
        time.sleep(0.05)
    raise AssertionError(f"{label}: last observation {value!r}")


def main(binary):
    with tempfile.TemporaryDirectory(prefix="loudnessd-cut-") as path, ExitStack() as stack:
        root = Path(path)
        env = dict(
            os.environ, PIPEWIRE_RUNTIME_DIR=path, PIPEWIRE_REMOTE="pipewire-0",
            XDG_RUNTIME_DIR=path, XDG_CONFIG_HOME=str(root / "config"),
            XDG_STATE_HOME=str(root / "state"), XDG_CACHE_HOME=str(root / "cache"),
        )
        env.pop("PIPEWIRE_CORE", None)

        def start(*args, **kwargs):
            log = stack.enter_context((root / f"{Path(args[0]).name}.log").open("wb"))
            process = subprocess.Popen(args, env=env, stdout=log, stderr=log, **kwargs)
            stack.callback(stop, process)
            return process

        def run(*args):
            return subprocess.check_output(args, env=env, timeout=5)

        def read_stream():
            status = json.loads(run(binary, "msg", "status-json"))
            return next((stream for stream in status["streams"]
                         if stream["application"] == "playback-cut-test"
                         and stream["output_lufs"] is not None), None)

        start("pipewire")
        wait_for(lambda: (root / "pipewire-0").is_socket(), bool, "private socket")
        start("wireplumber", "--profile", "policy")
        time.sleep(1)
        run(
            "pw-cli", "create-node", "adapter",
            "{ factory.name=support.null-audio-sink node.name=cut-sink "
            "media.class=Audio/Sink object.linger=true node.always-process=true "
            "audio.position=[ FL FR ] }",
        )
        graph = json.loads(run("pw-dump"))
        assert all(
            item.get("info", {}).get("props", {}).get("device.api") not in ("alsa", "bluez5")
            for item in graph
        ), "private graph unexpectedly includes hardware"

        player = start(
            "pw-cat", "--playback", "--raw", "--format", "f32", "--rate", "48000",
            "--channels", "2", "--target", "cut-sink", "--properties",
            "application.id=playback-cut-test", "-", stdin=subprocess.PIPE,
        )
        samples = tone(0.27)

        def feed():
            try:
                with player.stdin as pipe:
                    while player.poll() is None:
                        pipe.write(samples)
                        pipe.flush()
            except BrokenPipeError:
                pass

        threading.Thread(target=feed, daemon=True).start()
        config = root / "loudnessd.toml"
        config.write_text("[defaults]\ncapture = false\n")
        start(binary, "--daemon", "--config", str(config))
        wait_for(lambda: (root / "loudnessd.sock").is_socket(), bool, "daemon socket")
        loud = wait_for(
            read_stream,
            lambda s: s and s["gain_db"] < -3 and abs(s["output_lufs"] + 16) < 0.75,
            "loud passage should be cut close to target",
        )
        time.sleep(4)
        near_target_tone = tone(0.1599)
        samples = near_target_tone

        def small_cut(s):
            return (
                s and s["node_serial"] == loud["node_serial"]
                and abs(s["source_lufs"] + 15.92) < 0.04 and -0.22 < s["gain_db"] < -0.02
                and abs(s["output_lufs"] + 16) < 0.15 and abs(s["limiter_db"]) < 0.01
                and s["fast_cut_hold_seconds"] == 0
            )

        settled = wait_for(
            read_stream, lambda s: small_cut(s) and s["reference_lufs"] > -13,
            "near-target passage needs a small cut despite a loud P90",
            timeout=12,
        )
        print(f"PASS: P90 {settled['reference_lufs']:.2f} LUFS, "
              f"input {settled['source_lufs']:.2f} LUFS, "
              f"gain {settled['gain_db']:.2f} dB, output {settled['output_lufs']:.2f} LUFS")

        samples = tone(0.33)
        wait_for(
            read_stream,
            lambda s: s and s["fast_cut_hold_seconds"] > 0.5 and s["gain_db"] < -2,
            "short loud burst should still trigger the fast cut",
        )
        samples = near_target_tone
        wait_for(read_stream, small_cut, "release transient attenuation", timeout=12)
        for _ in range(10):
            assert small_cut(read_stream()), "a steady passage must not trigger another cut"
            time.sleep(0.1)
        print("PASS: transient fast cut holds, then releases to stable near-target playback")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: dbus-run-session -- python3 playback-cut.py LOUDNESSD")
    main(str(Path(sys.argv[1]).resolve(strict=True)))
