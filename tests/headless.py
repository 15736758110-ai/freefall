"""Wayland acceptance tests. The live path is opt-in and restricted to an isolated display."""

import argparse
import asyncio
import io
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from PIL import Image, ImageChops, ImageOps
from voice import inject, stop, virtual_audio

ROOT = Path(__file__).resolve().parents[1]
APPS = {"mousepad": "org.xfce.mousepad", "galculator": "galculator"}
PROMPTS = {
    "mousepad": (
        'Open Mousepad. Type exactly "Freefall is running" into its empty document. '
        "Draw a cyan rectangular outline around that line and add a separate large cyan ink label "
        "NATIVE below it. Leave the drawing on screen."
    ),
    "galculator": (
        "Open Galculator. Use the keyboard to calculate 17 times 6. After the answer is visible, "
        "draw a cyan rectangular outline around the calculator's display "
        "and add a separate large cyan ink label TOTAL below it. Leave the drawing on screen."
    ),
}


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def run(*args):
    return subprocess.check_output(args, timeout=4)


def sway(command):
    return json.loads(run("swaymsg", "-r", "-t", command))


def find_app(app):
    nodes = [sway("get_tree")]
    while nodes:
        node = nodes.pop()
        if node.get("app_id") == APPS[app] and node.get("visible") and node.get("pid"):
            return node["pid"]
        nodes.extend(node["nodes"] + node["floating_nodes"])
    return None


def wait_for(condition, message, timeout=4):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = condition()
        if result:
            return result
        time.sleep(0.05)
    raise RuntimeError(message)


@contextmanager
def desktop(output):
    home = Path.home()
    config = home / "sway.conf"
    config.write_text("xwayland disable\noutput * mode 1280x720\nseat seat0 fallback true\n")
    with (output / "sway.log").open("wb") as log:
        server = subprocess.Popen(["sway", "-c", config], stdout=log, stderr=log)
        try:
            wayland = wait_for(lambda: next((p for p in home.glob("wayland-*") if p.is_socket()), None), "No display")
            ipc = wait_for(lambda: next(home.glob(f"sway-ipc.*.{server.pid}.sock"), None), "No Sway socket")
            os.environ.update(WAYLAND_DISPLAY=wayland.name, SWAYSOCK=str(ipc))
            require(ipc.is_socket() and Path(os.environ["XDG_RUNTIME_DIR"]) == home, "Unexpected socket")
            require(
                not any(os.getenv(key) for key in ("DISPLAY", "HYPRLAND_INSTANCE_SIGNATURE", "WAYLAND_SOCKET")),
                "Host display detected",
            )
            require(os.environ["YDOTOOL_SOCKET"] == str(home / "blocked"), "Host input enabled")
            outputs = sway("get_outputs")
            require([o["name"] for o in outputs] == ["HEADLESS-1"], "Refusing input outside private display")
            yield
        finally:
            server.terminate()
            try:
                server.wait(timeout=3)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()


def capture():
    return Image.open(io.BytesIO(run("grim", "-"))).convert("RGB")


def cyan(image):
    red, green, blue = image.split()
    return ImageChops.subtract(ImageChops.darker(green, blue), red).point(lambda value: 255 if value > 110 else 0)


def ocr(image):
    buf = io.BytesIO()
    ImageOps.expand(image, 10, 255).resize(((image.width + 20) * 3, (image.height + 20) * 3)).save(buf, format="PNG")
    text = subprocess.check_output(["tesseract", "stdin", "stdout", "--psm", "7"], input=buf.getvalue(), timeout=5)
    return " ".join(text.decode().strip().split())


def check_box(mask, points):
    from freefall.ink import ink_point

    coords = []
    for value in points:
        coords.append(ink_point(value, coords[-1] if coords else None))
    left, right = min(x for x, _ in coords), max(x for x, _ in coords)
    top, bottom = min(y for _, y in coords), max(y for _, y in coords)
    require(right - left > 60 and bottom - top > 12, "Outline too small")
    corners = [(left, top), (right, top), (right, bottom), (left, bottom), (left, top)]
    for (x, y), (ex, ey) in zip(corners, corners[1:]):
        hits = 0
        for step in range(1, 20):
            xx, yy = round(x + step * (ex - x) / 20), round(y + step * (ey - y) / 20)
            hits += bool(mask.crop((xx - 4, yy - 4, xx + 5, yy + 5)).getbbox())
        require(hits >= 15, f"Missing side from {(x, y)} to {(ex, ey)} ({hits}/19)")


def check_label(mask, label, expected):
    from freefall.ink import ink_point

    x, y = map(round, ink_point(label["points"][0]))
    size = int(label["size"])
    region = mask.crop(
        (
            max(0, x - 5),
            max(0, y),
            min(mask.width, x + size * (len(expected) + 1)),
            min(mask.height, y + round(1.2 * size)),
        )
    )
    bounds = region.getbbox()
    require(bounds, "No visible label")
    actual = ocr(ImageOps.invert(region.crop(bounds)))
    require(actual.upper() == expected.upper(), f"Expected label {expected!r}, OCR saw {actual!r}")
    print(f"Four cyan edges and label {actual!r} verified on screen", flush=True)


def read_line(frame):
    # The Mousepad document begins just below its menu bar.
    line = frame.crop((5, 57, 178, 76)).getchannel("B")
    line = line.point(lambda value: 0 if value < 128 else 255)
    return ocr(line)


def read_result(frame):
    return ocr(frame.crop((1100, 61, 1265, 103)).convert("L"))


async def offline(output):
    from test_ink import BOX, LABEL

    from freefall.cli import LinuxDesktopBackend

    backend = LinuxDesktopBackend(dry_run=False)

    async def perform(command):
        status, error = await backend.execute_command(command)
        require(status == "succeeded", f"{command}: {error}")

    try:
        require(backend.sway and backend.supports_ink, "Sway and layer shell are required")
        for i, app in enumerate(APPS, 1):
            run("swaymsg", "workspace", str(i))
            await perform({"type": "computer.hotkey", "name": "spotlight"})
            await perform({"type": "computer.hotkey", "name": "spotlight"})
            await perform({"type": "computer.text", "text": app.title()})
            await perform({"type": "computer.press", "key": "enter"})
            pid = wait_for(lambda: find_app(app), f"{app} window never appeared")
            print(f"Verified {app} window, pid {pid}", flush=True)
            if app == "mousepad":
                await perform({"type": "computer.text", "text": "Freefall is running"})
                await asyncio.sleep(0.2)
                image = capture()
                image.save(output / "typing.png")
                line = read_line(image)
                require(line == "Freefall is running", f"Unexpected typed line {line!r}")
            else:
                await asyncio.sleep(0.2)
                await perform({"type": "computer.move", "x": {"absolute": 130}, "y": {"absolute": 550}})
                await perform({"type": "computer.click", "button": "left"})
                for ch in "7*6":
                    await perform({"type": "computer.press", "character": ch})
                await perform({"type": "computer.press", "key": "enter"})
                await asyncio.sleep(0.15)
                image = capture()
                image.save(output / "calculator.png")
                result = read_result(image)
                require(result == "102", f"Expected 17 × 6 = 102, saw {result!r}")
                print("Verified click and keyboard calculation 17 × 6 = 102", flush=True)

        await asyncio.sleep(0.2)
        before = capture()
        await perform(BOX)
        await perform(LABEL)
        await asyncio.sleep(0.15)
        frame = capture()
        frame.save(output / "ink.png")
        mask = cyan(frame)
        check_box(mask, BOX["points"])
        check_label(mask, LABEL, "Hello World")
        await perform({"type": "annotations.clear"})
        await asyncio.sleep(0.15)
        diff = ImageChops.difference(capture(), before)
        require(not diff.crop((130, 240, 500, 460)).getbbox(), "Clear left marks")
    finally:
        backend.close()


def trace_events(path):
    if not path.exists():
        return []
    # The writer may still be appending the last line.
    return [json.loads(line) for line in path.read_text().splitlines(keepends=True) if line.endswith("\n")]


def live(output, args, app):
    trace = output / "session.jsonl"
    command = [args.binary] if args.binary else [sys.executable, "-m", "freefall"]
    command.extend(
        [
            "--mode",
            "linux",
            "--transport",
            args.transport,
            "--live-input",
            "--trace",
            trace,
            "--timeout",
            str(args.timeout),
        ]
    )
    if args.voice:
        command.extend(["--mic", "--play-audio", "--speak-labels", "--audio-output", output / "remote.wav"])
    else:
        command.extend(["--prompt", PROMPTS[app]])
    expected = "NATIVE" if app == "mousepad" else "TOTAL"
    verified = False
    error = "No labeled box"
    deadline = time.monotonic() + args.timeout + 15
    with (output / "session.log").open("wb") as log:
        proc = subprocess.Popen(command, stdout=log, stderr=log)
        speech = None
        try:
            if args.voice:
                speech = inject(
                    "Open the calculator app called Galculator, with a G. "
                    "Use your keyboard to calculate seventeen times six. "
                    "Put a cyan box around the result display. "
                    "Below the box, draw a large cyan label saying Total, in capital letters."
                )
            while proc.poll() is None:
                require(time.monotonic() < deadline, "Client failed to shut down")
                time.sleep(0.2)
                if verified or not find_app(app):
                    continue
                events = trace_events(trace)
                commands = [
                    u["command"]
                    for item in events
                    if item["dir"] == "in"
                    for u in item["event"].get("updates", [])
                    if u["op"] == "ready"
                ]
                strokes = [c for c in commands if c.get("tool", "").startswith("pen")]
                labels = [c for c in commands if c.get("tool") == "text1" and c.get("text", "").upper() == expected]
                image = capture()
                image.save(output / "screen.png")
                if not strokes or not labels:
                    continue
                try:
                    mask = cyan(image)
                    check_box(mask, strokes[-1]["points"])
                    check_label(mask, labels[-1], expected)
                    if app == "mousepad":
                        line = read_line(image)
                        require(line == "Freefall is running", f"Unexpected document text {line!r}")
                    else:
                        result = read_result(image)
                        require(result == "102", f"Expected calculator result 102, saw {result!r}")
                    verified = True
                    if args.voice:
                        time.sleep(2)
                    proc.send_signal(signal.SIGINT)
                except RuntimeError as exc:
                    error = str(exc)
        finally:
            if speech:
                stop(speech)
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=5)
    require(proc.returncode == 0, f"Client exited with {proc.returncode}")
    events = trace_events(trace)
    if args.voice:
        require(all(not item["event"].get("prompt") for item in events if item["dir"] == "start"), "Text prompt sent")
        stats = next(e["event"] for e in events if e["dir"] == "stats" and e["event"]["final"])
        require(stats["tx_peak"] > 1000 and stats["audio_tx"] > 100, "No speech sent")
        print(f"Microphone peak {stats['tx_peak']}, sent {stats['audio_tx']}, received {stats['audio_rx']} packets")
    require(any(e["dir"] == "end" for e in events), "Missing disconnect")
    require(not any(e["event"].get("type") == "error" for e in events), "Protocol error")
    ready = [
        u["command_id"] for e in events if e["dir"] == "in" for u in e["event"].get("updates", []) if u["op"] == "ready"
    ]
    results = [r for e in events if e["dir"] == "out" for r in e["event"].get("results", [])]
    require(ready and ready == [r["command_id"] for r in results], "Missing or duplicate acknowledgments")
    require(all(r["status"] == "succeeded" for r in results), "Command failed")
    require(verified, f"Failed {app} screen check: {error}")
    print(f"{app}: {len(ready)} commands acknowledged, disconnected", flush=True)


def launch(output, args, app):
    with tempfile.TemporaryDirectory(prefix="freefall-") as tmp:
        home = Path(tmp)
        apps = home / "share/applications"
        apps.mkdir(parents=True)
        for folder in ("cache", ".config", "state"):
            (home / folder).mkdir()
        bus = home / "bus.conf"
        bus.write_text(
            "<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>"
            '<policy context="default"><allow send_destination="*"/><allow receive_sender="*"/>'
            '<allow own="*"/></policy></busconfig>'
        )
        for name in APPS:
            exe = shutil.which(name)
            require(exe, f"Missing {name}. Use the headless Nix shell.")
            (apps / f"{name}.desktop").write_text(
                f"[Desktop Entry]\nName={name.title()}\nType=Application\nExec={exe}\n"
            )
        env = os.environ.copy()
        for key in (
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "HYPRLAND_INSTANCE_SIGNATURE",
            "SWAYSOCK",
            "DBUS_SESSION_BUS_ADDRESS",
            "CODEX_HOME",
            "PYTHONPATH",
        ):
            env.pop(key, None)
        if args.live:
            env["CODEX_HOME"] = str(Path(os.environ.get("CODEX_HOME", "~/.codex")).expanduser().resolve())
        if not args.binary:
            env["PYTHONPATH"] = str(ROOT / "src")
            env["PATH"] = f"{ROOT}/native/target/release:{env['PATH']}"
        env.update(
            HOME=tmp,
            XDG_RUNTIME_DIR=tmp,
            XDG_DATA_HOME=str(home / "share"),
            XDG_DATA_DIRS=str(home / "share"),
            XDG_CONFIG_HOME=str(home / ".config"),
            XDG_STATE_HOME=str(home / "state"),
            XDG_CACHE_HOME=str(home / "cache"),
            YDOTOOL_SOCKET=str(home / "blocked"),
            GDK_BACKEND="wayland",
            GTK_USE_PORTAL="0",
            NO_AT_BRIDGE="1",
            WLR_BACKENDS="headless",
            WLR_RENDERER="pixman",
            WLR_LIBINPUT_NO_DEVICES="1",
            WLR_HEADLESS_OUTPUTS="1",
            XDG_CURRENT_DESKTOP="sway",
        )
        with (output / "desktop.log").open("wb") as log:
            return subprocess.run(
                [
                    "dbus-run-session",
                    f"--config-file={bus}",
                    "--",
                    sys.executable,
                    __file__,
                    *sys.argv[1:],
                    "--child",
                    output,
                    app,
                ],
                env=env,
                stderr=log,
            ).returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true", help="Use a real, metered Skydive session per case")
    parser.add_argument("--voice", action="store_true", help="Use a virtual mic and record the private readback sink")
    parser.add_argument("--transport", default="rust", choices=["chrome", "rust"])
    parser.add_argument("--case", choices=APPS)
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--timeout", type=float, default=15)
    parser.add_argument("--binary", type=Path, help="Test an installed Freefall executable")
    parser.add_argument("--artifacts", type=Path, help="Parent directory for private logs and screenshots")
    parser.add_argument("--child", nargs=2, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.voice:
        if not args.live or args.transport != "rust" or args.case == "mousepad":
            parser.error("--voice requires --live with the Rust calculator case")
        args.case = "galculator"
    if args.repeat < 1 or not 0 < args.timeout <= 120:
        parser.error("Use a positive repeat count and a timeout of at most 120 seconds")
    if args.child:
        output, app = args.child
        sys.path.insert(0, str(ROOT / "src"))
        with desktop(Path(output)):
            if args.voice:
                with virtual_audio(Path(output)):
                    live(Path(output), args, app)
            elif args.live:
                live(Path(output), args, app)
            else:
                asyncio.run(offline(Path(output)))
        return
    cases = ([args.case] if args.case else list(APPS)) if args.live else ["offline"]
    directory = Path(tempfile.mkdtemp(dir=args.artifacts, prefix="freefall-check-")).resolve()
    print(f"Artifacts in {directory}", flush=True)
    failures = []
    for i in range(args.repeat):
        for app in cases:
            output = directory / f"{app}-{i + 1}"
            output.mkdir()
            if launch(output, args, app):
                print((output / "desktop.log").read_text()[-1200:], file=sys.stderr)
                failures.append(output.name)
    if failures:
        sys.exit(f"Failed: {', '.join(failures)}")
    print(f"Passed {args.repeat * len(cases)} private desktop cases")


if __name__ == "__main__":
    main()
