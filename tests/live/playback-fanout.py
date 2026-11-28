#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Qualify playback fan-out against a disposable PipeWire server."""

from contextlib import ExitStack
import json
import math
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import threading
import time


def wait_for(probe, label, timeout=12):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = probe()
        if value:
            return value
        time.sleep(0.05)
    raise AssertionError(f"timed out waiting for {label}")


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def main(binary):
    with tempfile.TemporaryDirectory(prefix="loudnessd-fanout-") as directory, ExitStack() as stack:
        root = Path(directory)
        env = {
            "PATH": os.environ["PATH"],
            "HOME": directory,
            "PIPEWIRE_RUNTIME_DIR": directory,
            "PIPEWIRE_REMOTE": "pipewire-0",
            "XDG_RUNTIME_DIR": directory,
            "XDG_CONFIG_HOME": str(root / "config"),
            "XDG_STATE_HOME": str(root / "state"),
            "XDG_CACHE_HOME": str(root / "cache"),
            "DBUS_SESSION_BUS_ADDRESS": os.environ["DBUS_SESSION_BUS_ADDRESS"],
        }
        logs = []

        def start(*args, **kwargs):
            path = root / f"process-{len(logs)}.log"
            logs.append(path)
            log = stack.enter_context(path.open("wb"))
            process = subprocess.Popen(args, env=env, stdout=kwargs.pop("stdout", log),
                                       stderr=log, **kwargs)
            stack.callback(stop, process)
            return process

        def run(*args):
            return subprocess.check_output(args, env=env, text=True, timeout=5)

        def graph():
            return json.loads(run("pw-dump"))

        def node(name):
            return next((obj["id"] for obj in graph()
                         if obj["type"] == "PipeWire:Interface:Node"
                         and obj["info"]["props"].get("node.name") == name), None)

        def node_links(objects):
            return [obj["info"] for obj in objects if obj["type"] == "PipeWire:Interface:Link"]

        def port_links(objects, output, input_):
            return {(link["output-port-id"], link["input-port-id"])
                    for link in node_links(objects)
                    if (link["output-node-id"], link["input-node-id"]) == (output, input_)}

        def stereo_ports(node_id, direction, monitor=False):
            return {obj["info"]["props"].get("audio.channel"): obj["id"] for obj in graph()
                    if obj["type"] == "PipeWire:Interface:Port"
                    and obj["info"]["props"].get("node.id") == node_id
                    and obj["info"]["direction"] == direction
                    and bool(obj["info"]["props"].get("port.monitor", False)) == monitor}

        def sink(name, media_class="Audio/Sink"):
            run("pw-cli", "create-node", "adapter",
                f"{{ factory.name = support.null-audio-sink node.name = {name} "
                f"media.class = {media_class} object.linger = true node.always-process = true "
                "audio.position = [ FL FR ] }")
            return wait_for(lambda: node(name), name)

        def connect(source, destination, monitor=False):
            src = wait_for(lambda: stereo_ports(source, "output", monitor), "source ports")
            dst = wait_for(lambda: stereo_ports(destination, "input"), "sink ports")
            assert src.keys() == dst.keys() == {"FL", "FR"}, (src, dst)
            pairs = {(src[channel], dst[channel]) for channel in ("FL", "FR")}
            for out, in_ in sorted(pairs):
                run("pw-link", "-L", str(out), str(in_))
            return pairs

        def play_tone(name, target, application):
            player = start(
                "pw-cat", "--playback", "--raw", "--format", "f32", "--rate", "48000",
                "--channels", "2", "--target", target,
                "--properties", f"node.name={name} application.id={application}",
                "-", stdin=subprocess.PIPE,
            )
            samples = b"".join(struct.pack("<ff", *(2 * [0.03 * math.sin(
                2 * math.pi * 997 * i / 48000)])) for i in range(4800))

            def feed():
                try:
                    with player.stdin as pipe:
                        while player.poll() is None:
                            pipe.write(samples)
                            pipe.flush()
                except (BrokenPipeError, ValueError):
                    pass

            threading.Thread(target=feed, daemon=True).start()
            return player

        def status():
            return json.loads(run(binary, "msg", "status-json"))

        def start_daemon(config):
            daemon = start(binary, "--daemon", "--config", str(config))

            def ready():
                if daemon.poll() is not None:
                    raise AssertionError(f"daemon exited during startup: {daemon.returncode}")
                reply = subprocess.run([binary, "msg", "status-json"], env=env,
                                       capture_output=True, timeout=5)
                return reply.returncode == 0

            wait_for(ready, "loudnessd answering on its private socket")
            return daemon

        def command(*args):
            result = run(binary, "msg", *args)
            assert result.strip() == "ok", result

        def game_route(destinations):
            stream = next((s for s in status()["streams"] if s["node_id"] == game), None)
            if not stream or stream["route"] != "healthy" or stream["output_lufs"] is None:
                return False
            dsp = stream["filter_node_id"]
            objects = graph()
            if len(port_links(objects, game, dsp)) != 2:
                return False
            outputs = {link["input-node-id"] for link in node_links(objects)
                       if link["output-node-id"] == dsp}
            if outputs != destinations:
                return False
            return all(len(port_links(objects, dsp, target)) == 2
                       and not port_links(objects, game, target) for target in destinations)

        def share_chain(local, game, config):
            bus = sink("vencord-sink", "Audio/Sink/Virtual")
            virtual_source = sink("vencord-screen-share", "Audio/Source/Virtual")
            connect(bus, virtual_source, monitor=True)
            capture_name = f"venmic-loopback-capture-{game}-{bus}"
            playback_name = f"venmic-loopback-playback-{game}-{bus}"
            loopback = start(
                "pw-loopback", "--channels", "2", "--playback", "vencord-sink",
                "--capture-props", f"{{ node.name = {capture_name} node.autoconnect = false }}",
                "--playback-props", f"{{ node.name = {playback_name} }}",
            )
            capture = wait_for(lambda: node(capture_name), "Venmic capture half")
            playback = wait_for(lambda: node(playback_name), "Venmic playback half")
            connect(game, capture)
            wait_for(lambda: len(port_links(graph(), playback, bus)) == 2,
                     "Venmic playback routed to share bus")
            reader = start(
                "pw-cat", "--record", "--raw", "--format", "f32", "--rate", "48000",
                "--channels", "2", "--target", "vencord-screen-share", "--properties",
                "node.name=fanout-share-reader application.id=loudnessd.share-reader",
                "-", stdout=subprocess.DEVNULL,
            )
            consumer = wait_for(lambda: node("fanout-share-reader"), "final capture consumer")
            wait_for(lambda: len(port_links(graph(), virtual_source, consumer)) == 2,
                     "virtual share source routed to capture consumer")
            config.write_text("[defaults]\nplayback = true\ncapture = true\n")
            daemon = start_daemon(config)
            wait_for(lambda: game_route({local, capture}), "shared audio normalized at the game")

            def default_share_is_direct():
                current = status()
                managed = {s["node_id"] for s in current["streams"]}
                return (not {capture, playback, consumer} & managed
                        and len(port_links(graph(), virtual_source, consumer)) == 2)

            def share_has_filter():
                return any(s["node_id"] == consumer and s["route"] == "healthy"
                           and s["output_lufs"] is not None for s in status()["streams"])

            wait_for(default_share_is_direct, "no duplicate normalization on sharing path")
            command("set", "loudnessd.share-reader", "capture", "on")
            wait_for(share_has_filter, "explicit second stage at final capture")
            assert game_route({local, capture})
            command("reset", "loudnessd.share-reader")
            wait_for(default_share_is_direct, "default single normalization restored")
            command("set", "loudnessd.raw-share", "playback", "off")
            raw = play_tone("fanout-raw-share", "vencord-sink", "loudnessd.raw-share")
            raw_node = wait_for(lambda: node("fanout-raw-share"), "raw contributor")
            wait_for(lambda: len(port_links(graph(), raw_node, bus)) == 2, "raw source on share bus")
            wait_for(share_has_filter, "mixed share remains eligible for capture normalization")
            stop(raw)
            wait_for(default_share_is_direct, "single normalization after raw contributor ends")
            stop(daemon)
            assert daemon.returncode == 0, daemon.returncode
            stop(reader)
            stop(loopback)

        try:
            start("pipewire")
            wait_for(lambda: (root / "pipewire-0").is_socket(), "private PipeWire socket")
            start("wireplumber", "--profile", "policy")
            time.sleep(1)
            local = sink("fanout-local")
            share = sink("fanout-share")
            play_tone("fanout-game", "fanout-local", "loudnessd.fanout-test")
            game = wait_for(lambda: node("fanout-game"), "game node")
            local_direct = wait_for(
                lambda: (pairs if len(pairs := port_links(graph(), game, local)) == 2 else None),
                "stereo direct route to local playback",
            )
            share_direct = connect(game, share)
            wait_for(lambda: port_links(graph(), game, share) == share_direct, "stereo share route")

            config = root / "loudnessd.toml"
            config.write_text("[defaults]\nplayback = true\ncapture = false\n")
            daemon = start_daemon(config)
            try:
                wait_for(lambda: game_route({local, share}), "one upstream filter and both destinations")
            except AssertionError as error:
                raise AssertionError(f"{error}: {status().get('skipped_streams', [])}") from error
            command("disable")
            assert port_links(graph(), game, local) == local_direct
            assert port_links(graph(), game, share) == share_direct

            run("pw-cli", "destroy", str(share))
            command("enable")
            wait_for(lambda: game_route({local}), "filtered local-only route")
            share = sink("fanout-share")
            share_direct = connect(game, share)
            wait_for(lambda: game_route({local, share}), "new branch absorbed by upstream filter")

            run("pw-cli", "destroy", str(share))
            wait_for(lambda: game_route({local}), "local playback retained after share closes")
            share = sink("fanout-share")
            share_direct = connect(game, share)
            wait_for(lambda: game_route({local, share}), "replacement share connected")
            stop(daemon)
            assert daemon.returncode == 0, daemon.returncode
            assert port_links(graph(), game, local) == local_direct
            assert port_links(graph(), game, share) == share_direct

            daemon = start_daemon(config)
            wait_for(lambda: game_route({local, share}), "two active branches before crash")
            daemon.kill()
            daemon.wait(timeout=5)
            run("pw-cli", "destroy", str(share))
            daemon = start_daemon(config)
            wait_for(lambda: game_route({local}), "surviving local branch recovered after crash")
            stop(daemon)
            assert daemon.returncode == 0, daemon.returncode
            assert port_links(graph(), game, local) == local_direct
            print("PASS: stereo fan-out, bypass, live branch changes, shutdown, and crash recovery")

            if "--with-share" in sys.argv[2:]:
                share_chain(local, game, config)
                print("PASS: Venmic-style share normalized once by default, explicit capture override")
        except BaseException:
            for path in logs:
                print(f"--- {path.name} ---\n{path.read_text(errors='replace')[-8000:]}", file=sys.stderr)
            raise


if __name__ == "__main__":
    main(str(Path(sys.argv[1]).resolve(strict=True)))
