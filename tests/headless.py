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
from contextlib import asynccontextmanager, contextmanager, nullcontext
from pathlib import Path

from PIL import Image, ImageChops, ImageOps
from recording import record_screen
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


def windows():
    nodes = [sway("get_tree")]
    while nodes:
        node = nodes.pop()
        if node.get("visible") and node.get("pid"):
            yield node
        nodes.extend(node["nodes"] + node["floating_nodes"])


def find_app(app):
    return next((w["pid"] for w in windows() if w.get("app_id") == APPS[app]), None)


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


def ocr(image, mode=7):
    buf = io.BytesIO()
    ImageOps.expand(image, 10, 255).resize(((image.width + 20) * 3, (image.height + 20) * 3)).save(buf, format="PNG")
    text = subprocess.check_output(
        ["tesseract", "stdin", "stdout", "--psm", str(mode)], input=buf.getvalue(), timeout=5
    )
    return " ".join(text.decode().strip().split())


def ink_point(value, last=None):
    # Decode trace coordinates independently of the renderer under test.
    if isinstance(value, str):
        value = value.split(",")
    elif isinstance(value, dict):
        value = [value["x"], value["y"]]
    point = []
    for i, axis in enumerate(value):
        if isinstance(axis, dict):
            relative = "relative" in axis
            axis = axis["relative" if relative else "absolute"]
        else:
            relative = isinstance(axis, str) and axis.strip().startswith(("+", "-"))
        point.append(float(axis) + (last[i] if relative else 0))
    return point


def check_box(mask, points):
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
    return left, top, right, bottom


def check_label(mask, label, expected):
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
    check_text_pixels(region, expected)


def check_text_pixels(region, expected):
    bounds = region.getbbox()
    require(bounds, "No visible label")
    actual = ocr(ImageOps.invert(region.crop(bounds)))
    require(actual.upper() == expected.upper(), f"Expected label {expected!r}, OCR saw {actual!r}")
    print(f"Verified label {actual!r} on screen", flush=True)


def read_line(frame):
    # The Mousepad document begins just below its menu bar.
    line = frame.crop((5, 57, 178, 76)).getchannel("B")
    line = line.point(lambda value: 0 if value < 128 else 255)
    return ocr(line)


def read_result(frame):
    return ocr(frame.crop((1100, 61, 1265, 103)).convert("L"))


@asynccontextmanager
async def replay(*args):
    driver = await asyncio.create_subprocess_exec(
        ROOT / "target/release/examples/replay",
        *args,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
    )

    async def perform(command):
        driver.stdin.write(json.dumps(command).encode() + b"\n")
        await driver.stdin.drain()
        async with asyncio.timeout(15):
            while line := await driver.stdout.readline():
                if line.startswith(b"{"):
                    result = json.loads(line)
                    require(result["ok"], f"{command}: {result.get('error')}")
                    return
                print(line.decode().rstrip(), flush=True)
        raise RuntimeError(f"Replay exited before replying to {command}")

    try:
        yield perform
    finally:
        driver.stdin.close()
        try:
            require(await asyncio.wait_for(driver.wait(), 4) == 0, "Replay failed")
        except TimeoutError:
            driver.kill()
            await driver.wait()
            raise


async def offline(output):
    box = {
        "type": "computer.ink",
        "tool": "pen",
        "color": "cyan",
        "size": 6,
        "points": ["156,288", "464,288", "464,436", "156,436", "156,288"],
    }
    label = {
        "type": "computer.ink",
        "tool": "text1",
        "color": "cyan",
        "size": 28,
        "points": ["160,250"],
        "text": "Hello World",
    }
    async with replay("--live-input") as perform:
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
                await perform({"type": "computer.move", "x": {"absolute": 6}, "y": {"absolute": 66}})
                await perform({"type": "computer.drag", "button": "left"})
                for x in (50, 100, 150, 215):
                    await perform({"type": "computer.move", "x": {"absolute": x}, "y": {"absolute": 66}})
                await perform({"type": "computer.release"})
                await perform({"type": "computer.text", "text": "Freefall is working"})
                await asyncio.sleep(0.15)
                edited = capture()
                edited.save(output / "drag.png")
                line = read_line(edited)
                require(line == "Freefall is working", f"Drag did not select text, saw {line!r}")
                await perform(
                    {"type": "computer.text", "text": "".join(f"\nDocument line {n:02}" for n in range(1, 58))}
                )
                await perform({"type": "computer.hold", "key": "ctrl"})
                await perform({"type": "computer.press", "key": "home"})
                await perform({"type": "computer.release"})
                await asyncio.sleep(0.3)
                require(read_line(capture()) == "Freefall is working", "Could not return to top with Ctrl+Home")
                await perform({"type": "computer.scroll", "dy": -240, "dx": 0})
                await asyncio.sleep(0.4)
                scrolled = capture()
                scrolled.save(output / "scroll.png")
                require(read_line(scrolled) != "Freefall is working", "Scroll down left editor at top")
                await perform({"type": "computer.scroll", "dy": 480, "dx": 0})
                await asyncio.sleep(0.4)
                require(read_line(capture()) == "Freefall is working", "Scroll up did not return to top")
                print("Verified drag selection, replacement, Ctrl+Home and both scroll directions", flush=True)
            else:
                await asyncio.sleep(0.2)
                await perform({**box, "points": ["120,550", "140,550"], "size": 36})
                await asyncio.sleep(0.15)
                require(cyan(capture()).getpixel((130, 550)), "Missing ink over calculator button 1")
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
                await perform({"type": "annotations.clear"})
                print("Verified click through visible ink and keyboard calculation 17 × 6 = 102", flush=True)

        await asyncio.sleep(0.2)
        before = capture()
        await perform(box)
        await perform(label)
        await asyncio.sleep(0.15)
        frame = capture()
        frame.save(output / "ink.png")
        mask = cyan(frame)
        check_box(mask, box["points"])
        check_label(mask, label, "Hello World")
        await perform({"type": "annotations.clear"})
        await asyncio.sleep(0.15)
        diff = ImageChops.difference(capture(), before)
        require(not diff.crop((130, 240, 500, 460)).getbbox(), "Clear left marks")

    # Let GTK repaint after the live replay's virtual pointer disappears.
    await asyncio.sleep(0.35)
    baseline = capture()
    baseline.save(output / "before-overlay-only.png")
    async with replay() as perform:
        await perform({"type": "computer.move", "x": {"absolute": 310}, "y": {"absolute": 360}})
        await perform({"type": "computer.click", "button": "left"})
        willow = {**label, "points": ["190,315"], "size": 58, "text": "WILLOW"}
        await perform(willow)
        await perform({"type": "computer.text", "text": "97"})
        await perform({"type": "computer.press", "key": "enter"})
        await asyncio.sleep(0.2)
        frame = capture()
        frame.save(output / "overlay-only.png")
        check_label(cyan(frame), willow, "WILLOW")
        require(read_result(frame) == "102", "Overlay-only input changed the calculator")
    await asyncio.sleep(0.15)
    cleared = capture()
    cleared.save(output / "after-overlay-only.png")
    changes = ImageChops.difference(cleared, baseline).getbbox()
    require(not changes, f"Desktop changed during overlay-only replay at {changes}")
    print("Verified overlay-only replay blocked clicks and typing and cleared on exit", flush=True)


def trace_events(path):
    if not path.exists():
        return []
    # The writer may still be appending the last line.
    return [json.loads(line) for line in path.read_text().splitlines(keepends=True) if line.endswith("\n")]


def ready_updates(events):
    return [u for item in events if item["dir"] == "in" for u in item["event"].get("updates", []) if u["op"] == "ready"]


def verified_commands(events):
    require(any(e["dir"] == "end" for e in events), "Missing disconnect")
    require(not any(e["event"].get("type") == "error" for e in events), "Protocol error")
    ready = ready_updates(events)
    ids = [u["command_id"] for u in ready]
    results = [r for e in events if e["dir"] == "out" for r in e["event"].get("results", [])]
    require(ids and len(set(ids)) == len(ids) and ids == [r["command_id"] for r in results], "Bad acknowledgments")
    require(all(r["status"] == "succeeded" for r in results), "Command failed")
    return [u["command"] for u in ready]


def check_screen(output, events, app, label, edited):
    commands = [u["command"] for u in ready_updates(events)]
    strokes = [c for c in commands if c.get("tool", "").startswith("pen")]
    labels = [c for c in commands if c.get("tool") == "text1" and c.get("text", "").upper() == label]
    frame = capture()
    frame.save(output)
    require(strokes and labels, f"Missing box or label {label}")
    mask = cyan(frame)
    left, top, right, bottom = check_box(mask, strokes[-1]["points"])
    if app == "mousepad":
        target = (8, 61, 173, 71)
        line = read_line(frame)
        expected = "Freefall is working" if edited else "Freefall is running"
        require(line == expected, f"Unexpected document text {line!r}")
    else:
        target = (1204, 71, 1256, 94)
        result = read_result(frame)
        require(result == "102", f"Expected calculator result 102, saw {result!r}")
    x1, y1, x2, y2 = target
    require(left <= x1 and top <= y1 and right >= x2 and bottom >= y2, f"Box missed the {app} content")
    _, label_y = ink_point(labels[-1]["points"][0])
    require(label_y >= bottom, f"Label {label} was not below the box")
    check_label(mask, labels[-1], label)


PICTURES = {
    "house": "Draw a simple colorful house with a triangular red roof, a blue door, two windows and a yellow sun.",
    "lake": (
        "Draw a colorful landscape filling the canvas. Include turquoise water along the bottom, two green "
        "mountains with white snowcaps, a yellow sun, and a little red sailboat with a white sail in the "
        "foreground. Use bold filled colors. No text."
    ),
}


def paint(output, args):
    trace = output / "session.jsonl"
    command = [args.binary]
    with (output / "session.log").open("wb") as log:
        subprocess.run(
            [
                *command,
                "--mode",
                "linux",
                "--transport",
                "rust",
                "--live-input",
                "--no-overlay",
                "--trace",
                trace,
                "--timeout",
                str(args.timeout),
                "--prompt",
                f"Open KolourPaint. {PICTURES[args.paint]} Use the app's drawing tools and mouse drags. "
                "Do not save or close the picture. When the drawing is complete, hang up.",
            ],
            stdout=log,
            stderr=log,
            check=True,
            timeout=args.timeout + 10,
        )
    frame = capture()
    frame.save(output / "painting.png")
    (output / "windows.json").write_text(json.dumps(sway("get_tree")))
    require(find_app("kolourpaint"), "KolourPaint not visible")
    events = trace_events(trace)
    commands = [cmd["type"] for cmd in verified_commands(events)]
    print(f"KolourPaint received {len(commands)} commands including {commands.count('computer.drag')} drags")
    require("computer.ink" not in commands and "computer.drag" in commands, "Expected drawing in the app")
    r, g, b = frame.crop((72, 92, 470, 390)).split()
    color = ImageChops.subtract(
        ImageChops.lighter(r, ImageChops.lighter(g, b)), ImageChops.darker(r, ImageChops.darker(g, b))
    )
    require(sum(color.histogram()[75:]) > 500, "No colored drawing in the canvas")


WEB_CASES = {
    "reply": (
        ["https://en.wikipedia.org/wiki/Saturn"],
        "What planet is this page about? Tell me one quick fact about it.",
    ),
    "guide": (
        ["https://en.wikipedia.org/wiki/Saturn"],
        "Write the word Rings, in all capital letters, directly below the photo of the planet. "
        "Use large bright cyan lettering. Also draw a bright cyan rectangle around the photo.",
    ),
    "browse": (
        ["https://www.wikipedia.org/"],
        "Use Chrome. On Wikipedia's home page search for Saturn and go to the article about the planet. "
        "Find the link in that article to Titan, its largest moon. Ctrl-click that link to open it in a new "
        "tab and switch to that tab. Click the main photo of Titan to enlarge it. "
        "Leave the large moon photo visible and hang up. Stay on Wikipedia.",
    ),
    "haiku": (
        ["https://en.wikipedia.org/wiki/Mount_Fuji", Path(__file__).with_name("verse.html").resolve().as_uri()],
        "Use the two open browser windows. Select just the main article heading on Wikipedia on the left by "
        "dragging across it. Copy it with Ctrl+C and paste with Ctrl+V into the title field on the right. "
        "Do not type the title manually. Write your own vivid 5-7-5 English haiku about the subject in the "
        "poem field, exactly three short lines. Then change the font to Serif, center the text and hang up. "
        "Leave the finished page visible.",
    ),
    "todo": (
        ["https://todomvc.com/examples/react/dist/"],
        "In this TodoMVC demo, add three separate tasks in this order: Pack the tent, Find a trail, "
        "Watch the sunrise. Check off the first two and click Active to show just the remaining task. "
        "Then click All again to display the whole list and hang up.",
    ),
    "plot": (
        ["https://www.desmos.com/calculator"],
        "In the open Desmos graphing calculator use the expression list to plot a big smiley face with "
        "a circular head, two circular eyes and an upward-curving smile. Use equations with domain "
        "restrictions as needed. Fit it nicely in view. Do not save or log in. When finished, hang up.",
    ),
}


@contextmanager
def demo_windows(output, which):
    chrome = shutil.which("google-chrome") or shutil.which("google-chrome-stable") or shutil.which("chromium")
    require(chrome, "Chrome or Chromium is required")
    processes = []
    with (output / "windows.log").open("wb") as log:
        try:
            for index, url in enumerate(WEB_CASES[which][0]):
                proc = subprocess.Popen(
                    [
                        chrome,
                        "--ozone-platform=wayland",
                        f"--user-data-dir={Path.home()}/browser{index}",
                        "--no-first-run",
                        "--no-default-browser-check",
                        "--disable-background-networking",
                        "--disable-extensions",
                        "--password-store=basic",
                        "--mute-audio",
                        f"--app={url}" if which == "haiku" else url,
                    ],
                    env={k: v for k, v in os.environ.items() if k != "CODEX_HOME"},
                    stdout=log,
                    stderr=log,
                )
                processes.append(proc)
                wait_for(lambda: any(w["pid"] == proc.pid for w in windows()), "No browser window", timeout=8)
            time.sleep(3)
            capture().save(output / "before.png")
            yield
        finally:
            for proc in reversed(processes):
                stop(proc)


def spans(projection, minimum):
    start = None
    for i, active in enumerate([*projection, 0]):
        if active and start is None:
            start = i
        elif not active and start is not None:
            if i - start >= minimum:
                yield start, i
            start = None


def read_overlay(frame, before, cleared):
    # Ignore page text and browser animations. Read only regions that appeared and disappeared with the ink.
    changed = ImageChops.darker(ImageChops.difference(frame, before), ImageChops.difference(frame, cleared))
    diff = changed.convert("L").point(lambda n: 255 if n > 24 else 0)
    lines = []
    for top, bottom in spans(diff.getprojection()[1], 12):
        row = diff.crop((0, top, frame.width, bottom))
        for left, right in spans(row.getprojection()[0], 20):
            bounds = row.crop((left, 0, right, row.height)).getbbox()
            region = frame.crop((left + 3, top + bounds[1], right - 3, top + bounds[3])).convert("L")
            if region.resize((1, 1)).getpixel((0, 0)) < 128:
                region = ImageOps.invert(region)
            lines.append(ocr(ImageOps.autocontrast(region, cutoff=3), mode=6).strip("| "))
    return " ".join(lines)


def check_guide(frame, cleared, commands):
    strokes = [cmd for cmd in commands if cmd.get("tool", "").startswith("pen")]
    labels = [cmd for cmd in commands if cmd.get("tool") == "text1"]
    require(strokes, "Missing photo box")
    received = [cmd["text"] for cmd in labels]
    require(received and received[-1] == "RINGS", f"Expected RINGS label, received {received!r}")
    mask = cyan(frame)
    left, top, right, bottom = map(round, check_box(mask, strokes[-1]["points"]))
    # The label's background can touch the border. Read only the letters below a visible gap.
    below = mask.crop((left, bottom, right, frame.height))
    rows = below.getprojection()[1]
    require(0 in rows, "No gap below the photo box")
    check_text_pixels(below.crop((0, rows.index(0) + 1, below.width, below.height)), "RINGS")
    # The Saturn photo has a black background surrounding a lighter disk.
    require(235 < right - left < 430 and 85 < bottom - top < 215, "Unexpected photo box size")
    picture = cleared.crop((left + 5, top + 5, right - 5, bottom - 5)).convert("L")
    dark = sum(picture.histogram()[:25]) / (picture.width * picture.height)
    require(
        0.25 < dark < 0.86 and picture.getpixel((picture.width // 2, picture.height // 2)) > 60, "Box missed Saturn"
    )
    require(not cyan(cleared).crop((left, top, right, frame.height)).getbbox(), "Cyan ink remained after clear")
    print("Verified spoken follow-up marked the planet photo and cleared cleanly", flush=True)


def spoken_reply(output, args):
    trace = output / "session.jsonl"
    path = output / "session.log"
    command = [args.binary]
    command.extend(
        [
            "--mode",
            "linux",
            "--interactive",
            "--transport",
            "rust",
            "--trace",
            trace,
            "--mic",
            "--timeout",
            str(args.timeout),
        ]
    )
    with virtual_audio(output, record_mic=True), path.open("wb") as log:
        proc = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=log, stderr=log)
        deadline = time.monotonic() + args.timeout
        try:
            for turn in ["reply", "guide"] if args.web == "guide" else ["reply"]:
                first = len(ready_updates(trace_events(trace)))
                mic = inject(WEB_CASES[turn][1], monitors=2)
                try:
                    replies = []
                    while proc.poll() is None and time.monotonic() < deadline:
                        commands = [u["command"] for u in ready_updates(trace_events(trace))[first:]]
                        replies = [c["text"] for c in commands if c.get("tool") == "text1"]
                        answer = " ".join(replies).lower()
                        if turn == "reply":
                            complete = "saturn" in answer and len(answer.split()) >= 4
                        else:
                            complete = replies and any(c.get("tool", "").startswith("pen") for c in commands)
                        if mic.poll() == 0 and complete:
                            time.sleep(1.6 if turn == "reply" else 3.2)
                            capture().save(output / ("after.png" if turn == "reply" else "guide.png"))
                            break
                        time.sleep(0.1)
                    else:
                        raise RuntimeError(f"Incomplete {turn} response, received {replies!r}. Check {path}")
                finally:
                    stop(mic)
            proc.stdin.write(b"/clear\n")
            proc.stdin.flush()
            time.sleep(0.35)
            capture().save(output / "cleared.png")
            proc.stdin.write(b"/quit\n")
            proc.stdin.close()
            require(proc.wait(timeout=5) == 0, "Speech test exited early")
        finally:
            stop(proc)
    events = trace_events(trace)
    require(
        not any(e["event"].get("prompt") or e["event"].get("type") == "input.text.append" for e in events),
        "Spoken test sent text",
    )
    commands = verified_commands(events)
    require(not any(c["type"] == "computer.text" for c in commands), "Response typed into a window")
    stats = next(e["event"] for e in events if e["dir"] == "stats" and e["event"]["final"])
    require(stats["tx_peak"] > 1000 and stats["audio_tx"] > 100, "No voice input")
    cleared = Image.open(output / "cleared.png")
    answer = read_overlay(Image.open(output / "after.png"), Image.open(output / "before.png"), cleared)
    require("saturn" in answer.lower() and len(answer.split()) >= 4, f"Could not read the overlay: {answer!r}")
    print(f"Verified on-screen reply to speech: {answer!r}", flush=True)
    if args.web == "guide":
        check_guide(Image.open(output / "guide.png"), cleared, commands[first:])
    print(f"Microphone sent {stats['audio_tx']} packets, received {stats['audio_rx']} audio packets")


def browser_case(output, args):
    trace = output / "session.jsonl"
    command = [args.binary]
    with (output / "session.log").open("wb") as log:
        subprocess.run(
            [
                *command,
                "--mode",
                "linux",
                "--transport",
                "rust",
                "--live-input",
                "--no-overlay",
                "--trace",
                trace,
                "--timeout",
                str(args.timeout),
                "--prompt",
                WEB_CASES[args.web][1],
            ],
            stdout=log,
            stderr=log,
            check=True,
            timeout=args.timeout + 10,
        )
    capture().save(output / "after.png")
    events = trace_events(trace)
    commands = verified_commands(events)
    require(commands and commands[-1]["type"] == "computer.hangup", "No model hangup")
    if args.web == "haiku":
        copied = run("wl-paste", "--no-newline").decode().strip()
        require(copied == "Mount Fuji", f"Unexpected clipboard {copied!r}")
        require(not any(c.get("text", "").strip() == copied for c in commands), "Retyped the title")
        shortcuts = [
            key.get("character")
            for hold, key in zip(commands, commands[1:])
            if hold.get("key") == "ctrl" and hold["type"] == "computer.hold" and key["type"] == "computer.press"
        ]
        require("c" in shortcuts and "v" in shortcuts[shortcuts.index("c") + 1 :], "Expected Ctrl+C then Ctrl+V")
        print("Verified the article title on the private Wayland clipboard")
    print(f"Browser demo completed with {len(commands)} commands", flush=True)


def live(output, args, app):
    trace = output / "session.jsonl"
    command = [args.binary]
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
    if args.conversation:
        command.append("--interactive")
    elif args.voice:
        command.extend(["--mic", "--play-audio", "--speak-labels", "--audio-output", output / "remote.wav"])
    else:
        command.extend(["--prompt", PROMPTS[app]])
    steps = [(app, "NATIVE" if app == "mousepad" else "TOTAL", PROMPTS.get(app))]
    if args.conversation:
        steps = [
            ("mousepad", "NATIVE", PROMPTS["mousepad"]),
            (
                "mousepad",
                "EDITED",
                "In the same editor select all text with Ctrl+A. Replace it with exactly "
                '"Freefall is working". Draw a cyan rectangular outline around that line. '
                "Put a separate large cyan label EDITED below it.",
            ),
            ("galculator", "TOTAL", PROMPTS["galculator"]),
        ]
    verified = False
    error = "No labeled box"
    deadline = time.monotonic() + args.timeout + 15
    with (output / "session.log").open("wb") as log:
        proc = subprocess.Popen(command, stdin=subprocess.PIPE if args.conversation else None, stdout=log, stderr=log)
        speech = None
        try:
            if args.voice:
                speech = inject(
                    "Open the calculator app called Galculator, with a G. "
                    "Use your keyboard to calculate seventeen times six. "
                    "Put a cyan box around the result display. "
                    "Below the box, draw a large cyan label saying Total, in capital letters."
                )
            for index, (application, label, prompt) in enumerate(steps):
                verified = False
                error = f"Missing {application} window"
                if proc.stdin:
                    if index:
                        proc.stdin.write(b"/clear\n")
                        proc.stdin.flush()
                        # Exclude Sway's cyan focus border at the far right of the window.
                        wait_for(
                            lambda: not cyan(capture().crop((0, 40, 1276, 714))).getbbox(),
                            "Ink still visible after /clear",
                        )
                    proc.stdin.write((prompt + "\n").encode())
                    proc.stdin.flush()
                name = f"{index + 1}-{label.lower()}.png" if args.conversation else "screen.png"
                while proc.poll() is None:
                    require(time.monotonic() < deadline, "Client failed to shut down")
                    time.sleep(0.2)
                    if not find_app(application):
                        continue
                    try:
                        check_screen(output / name, trace_events(trace), application, label, label == "EDITED")
                        verified = True
                        break
                    except RuntimeError as exc:
                        error = str(exc)
                if not verified:
                    break
            if proc.poll() is None:
                if proc.stdin:
                    proc.stdin.write(b"/quit\n")
                    proc.stdin.close()
                else:
                    if args.voice:
                        time.sleep(2)
                    proc.send_signal(signal.SIGINT)
                proc.wait(timeout=7)
        finally:
            if speech:
                stop(speech)
            if proc.poll() is None:
                proc.send_signal(signal.SIGINT)
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    stop(proc)
    require(proc.returncode == 0, f"Client exited with {proc.returncode}")
    events = trace_events(trace)
    if args.voice:
        require(all(not item["event"].get("prompt") for item in events if item["dir"] == "start"), "Text prompt sent")
        stats = next(e["event"] for e in events if e["dir"] == "stats" and e["event"]["final"])
        require(stats["tx_peak"] > 1000 and stats["audio_tx"] > 100, "No speech sent")
        print(f"Microphone peak {stats['tx_peak']}, sent {stats['audio_tx']}, received {stats['audio_rx']} packets")
    if args.conversation:
        submissions = [e["event"]["event_id"] for e in events if e["event"].get("type") == "input.text.append"]
        accepted = [e["event"]["client_event_id"] for e in events if e["event"].get("type") == "input.accepted"]
        require(submissions == accepted and len(submissions) == len(steps), f"Missing text acknowledgment ({error})")
    require(not cyan(capture().crop((4, 40, 1276, 714))).getbbox(), "Ink remained after disconnect")
    ready = verified_commands(events)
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
        else:
            env["PATH"] = f"{ROOT}/target/release:{env['PATH']}"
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
    parser.add_argument(
        "--conversation", action="store_true", help="Send three typed tasks across two apps in one session"
    )
    parser.add_argument("--voice", action="store_true", help="Use a virtual mic and record the private readback sink")
    parser.add_argument(
        "--record", action="store_true", help="Save screen.mp4 and timestamped frames of the private desktop"
    )
    parser.add_argument("--web", choices=WEB_CASES, help="Use disposable browser windows on the private display")
    parser.add_argument(
        "--paint", nargs="?", const="house", choices=PICTURES, help="Draw inside KolourPaint with annotations disabled"
    )
    parser.add_argument("--transport", default="rust", choices=["chrome", "rust"])
    parser.add_argument("--case", choices=APPS)
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--timeout", type=float)
    parser.add_argument(
        "--binary", type=Path, default=ROOT / "target/release/freefall", help="Test an installed freefall executable"
    )
    parser.add_argument("--artifacts", type=Path, help="Parent directory for private logs and screenshots")
    parser.add_argument("--child", nargs=2, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.timeout is None:
        args.timeout = 50 if args.paint or args.web else 30 if args.conversation or args.voice else 20
    if args.web:
        if not args.live or args.transport != "rust" or args.conversation or args.voice or args.case or args.paint:
            parser.error("--web requires a standalone --live Rust session")
        args.case = args.web
    if args.paint:
        if not args.live or args.transport != "rust" or args.conversation or args.voice or args.case:
            parser.error("--paint requires a standalone --live Rust session")
        APPS["kolourpaint"] = "org.kde.kolourpaint"
        args.case = "kolourpaint"
    if args.conversation:
        if not args.live or args.transport != "rust" or args.voice or args.case:
            parser.error("--conversation requires --live with Rust and without --voice or --case")
        args.case = "conversation"
    if args.voice:
        if not args.live or args.transport != "rust" or args.case == "mousepad":
            parser.error("--voice requires --live with the Rust calculator case")
        args.case = "galculator"
    if args.repeat < 1 or not 0 < args.timeout <= 120:
        parser.error("Use a positive repeat count and a timeout of at most 120 seconds")
    if args.child:
        output, app = args.child
        with (
            desktop(Path(output)),
            demo_windows(Path(output), args.web) if args.web else nullcontext(),
            record_screen(Path(output)) if args.record else nullcontext(),
        ):
            if args.web in ("reply", "guide"):
                spoken_reply(Path(output), args)
            elif args.web:
                browser_case(Path(output), args)
            elif args.paint:
                paint(Path(output), args)
            elif args.voice:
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
