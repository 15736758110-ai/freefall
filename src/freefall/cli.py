#!/usr/bin/env python3
"""freefall signaling, computer backends and session control for Rust and browser WebRTC peers."""

import argparse
import asyncio
import io
import json
import os
import select
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid
from dataclasses import dataclass, field
from importlib.resources import files
from typing import Any, Optional

from aiohttp import ClientError, ClientSession, ClientTimeout, web
from PIL import Image, ImageDraw

from .ink import InkLayer
from .speech import Readback
from .transport import BrowserPeer, NativePeer, native_peer
from .wayland import BUTTONS, SHIFTED, VirtualInput, modifier_mask


def load_codex_auth() -> tuple[str, str]:
    path = os.path.expanduser(os.environ.get("CODEX_HOME", "~/.codex")) + "/auth.json"
    with open(path, "r", encoding="utf-8") as f:
        auth = json.load(f)
    tokens = auth["tokens"]
    return tokens["access_token"], tokens["account_id"]


def probe_environment() -> int:
    """Check Codex auth, Skydive usage/entitlement endpoints, and local Linux tooling (zero WebRTC usage)."""
    print("=== freefall Probe (account checks only, no WebRTC session) ===")
    ydotool_sock = os.environ.get("YDOTOOL_SOCKET") or (
        "/run/ydotoold/socket" if os.path.exists("/run/ydotoold/socket") else "(none)"
    )
    tools = {
        "WAYLAND_DISPLAY": os.environ.get("WAYLAND_DISPLAY") or "(unset)",
        "HYPRLAND": "yes" if os.environ.get("HYPRLAND_INSTANCE_SIGNATURE") else "no",
        "grim": shutil.which("grim") or "(missing)",
        "hyprctl": shutil.which("hyprctl") or "(missing)",
        "ydotool": f"{shutil.which('ydotool') or '(missing)'} [socket={ydotool_sock}]",
        "wtype": shutil.which("wtype") or "(missing)",
        "dms": shutil.which("dms") or "(missing)",
        "chrome": shutil.which("google-chrome")
        or shutil.which("google-chrome-stable")
        or shutil.which("chromium")
        or "(missing)",
    }
    try:
        import ctypes

        try:
            ctypes.CDLL("libgtk-layer-shell.so")
        except OSError:
            pass
        import gi

        gi.require_version("Gtk", "3.0")
        gi.require_version("GtkLayerShell", "0.1")
        from gi.repository import GtkLayerShell

        tools["gtk-layer-shell"] = f"ok (supported={GtkLayerShell.is_supported()})"
    except Exception as e:
        tools["gtk-layer-shell"] = f"unavailable ({e})"

    for k, v in tools.items():
        print(f"  {k:16s}: {v}")

    try:
        access_token, account_id = load_codex_auth()
    except Exception as e:
        print(f"\n[AUTH ERR] Could not load Codex auth: {e}")
        return 1

    print(f"\n  Codex account   : {account_id}")
    base_headers = {
        "Authorization": f"Bearer {access_token}",
        "ChatGPT-Account-ID": account_id,
        "Accept": "application/json",
        "User-Agent": "Skydive/1.0 (macOS) SkydiveEvents/1",
        "OAI-Client-Version": "26.1213.1002518",
    }
    for label, url, extra in [
        ("wham/usage", "https://chatgpt.com/backend-api/wham/usage", {}),
        ("tbo/primary", "https://chatgpt.com/backend-api/tbo/primary", {"X-OpenAI-Product-Sku": "aeon"}),
    ]:
        req = urllib.request.Request(url, headers={**base_headers, **extra})
        try:
            with urllib.request.urlopen(req, timeout=15) as resp:
                data = json.loads(resp.read().decode("utf-8"))
                if label == "wham/usage":
                    rl = data.get("rate_limit") or {}
                    pw = rl.get("primary_window") or {}
                    credits_info = data.get("credits") or {}
                    print(
                        f"  {label:16s}: plan={data.get('plan_type')} "
                        f"used={pw.get('used_percent')}% "
                        f"limit_reached={rl.get('limit_reached')} "
                        f"balance={credits_info.get('balance')}"
                    )
                else:
                    sel = data.get("selection") or {}
                    prof = data.get("profile") or {}
                    print(
                        f"  {label:16s}: available={sel.get('available')} "
                        f"profile={prof.get('display_name')} "
                        f"aeon_id={sel.get('aeon_id')}"
                    )
        except urllib.error.HTTPError as e:
            print(f"  {label:16s}: HTTP {e.code} {e.read().decode('utf-8', errors='replace')[:200]}")
        except Exception as e:
            print(f"  {label:16s}: ERROR {e}")
    return 0


# ---------------------------------------------------------------------------
# Pluggable Computer-Use Backends
# ---------------------------------------------------------------------------


class BaseBackend:
    width: int = 1280
    height: int = 720
    platform_hint: str = "Linux desktop"
    supports_ink: bool = False

    def render_jpeg(self) -> bytes:
        raise NotImplementedError

    async def execute_command(self, cmd: dict[str, Any]) -> tuple[str, Optional[str]]:
        """Execute a Skydive computer.* command. Returns (status, optional_output)."""
        raise NotImplementedError


@dataclass
class SandboxBackend(BaseBackend):
    """
    Interactive 2-step synthetic UI to prove continuous video -> action -> video -> action loop
    without touching the user's real desktop.
    """

    width: int = 1280
    height: int = 720
    platform_hint: str = "1280x720 Linux desktop"
    cursor_x: int = 640
    cursor_y: int = 100
    step: int = 1
    typed_text: str = ""
    clicks: list[tuple[int, int]] = field(default_factory=list)
    frame_no: int = 0
    supports_ink = True
    ink: InkLayer = field(init=False)
    ink_lock: threading.Lock = field(default_factory=threading.Lock, init=False)

    def __post_init__(self) -> None:
        self.ink = InkLayer(self.width, self.height)

    def render_jpeg(self) -> bytes:
        self.frame_no += 1
        img = Image.new("RGB", (self.width, self.height), (24, 28, 38))
        d = ImageDraw.Draw(img)

        # Top bar
        d.rectangle([0, 0, self.width, 44], fill=(15, 18, 25))
        d.text(
            (18, 14),
            f"freefall Sandbox  |  Step {self.step}/3  |  frame={self.frame_no}",
            fill=(220, 230, 245),
        )

        if self.step == 1:
            d.text((140, 180), "TASK STEP 1: Click the GREEN button on the LEFT.", fill=(240, 240, 240))
            # Green button: x=[160..460], y=[290..430], center=(310, 360)
            d.rectangle([160, 290, 460, 430], fill=(35, 175, 95), outline=(255, 255, 255), width=4)
            d.text((225, 352), "STEP 1: CLICK ME", fill=(255, 255, 255))
        elif self.step == 2:
            d.text((140, 120), "STEP 1 COMPLETE!", fill=(100, 240, 140))
            d.text((140, 180), "TASK STEP 2: Now click the BLUE button on the RIGHT.", fill=(240, 240, 240))
            # Blue button: x=[800..1120], y=[410..550], center=(960, 480)
            d.rectangle([800, 410, 1120, 550], fill=(45, 120, 230), outline=(255, 255, 255), width=4)
            d.text((865, 472), "STEP 2: FINISH", fill=(255, 255, 255))
        else:
            d.rectangle([280, 240, 1000, 460], fill=(30, 90, 55), outline=(140, 255, 180), width=4)
            d.text((480, 330), "ALL STEPS COMPLETE! YOU MAY STOP NOW.", fill=(255, 255, 255))
            if self.typed_text:
                d.text((420, 380), f"Typed: {self.typed_text}", fill=(220, 255, 220))

        with self.ink_lock:
            self.ink.composite(img)

        # Draw visible red/white cursor so the model sees pointer feedback live
        cx, cy = self.cursor_x, self.cursor_y
        d.polygon(
            [(cx, cy), (cx + 16, cy + 12), (cx + 6, cy + 14), (cx + 2, cy + 22)],
            fill=(255, 70, 70),
            outline=(255, 255, 255),
        )

        buf = io.BytesIO()
        img.save(buf, format="JPEG", quality=85)
        return buf.getvalue()

    async def execute_command(self, cmd: dict[str, Any]) -> tuple[str, Optional[str]]:
        ctype = cmd.get("type", "")
        if ctype in ("computer.ink", "annotations.clear", "computer.annotations.clear"):
            with self.ink_lock:
                self.ink.apply(cmd)
            return "succeeded", None
        if ctype == "computer.text":
            self.typed_text += cmd["text"]
            return "succeeded", None
        if ctype == "computer.move":
            x = cmd.get("x", {})
            y = cmd.get("y", {})
            if "absolute" in x:
                self.cursor_x = int(x["absolute"])
            elif "relative" in x:
                self.cursor_x += int(x["relative"])
            if "absolute" in y:
                self.cursor_y = int(y["absolute"])
            elif "relative" in y:
                self.cursor_y += int(y["relative"])
            print(f"  [SANDBOX] move -> ({self.cursor_x}, {self.cursor_y})", flush=True)
            return "succeeded", None

        if ctype == "computer.click":
            if "x" in cmd and isinstance(cmd["x"], dict) and "absolute" in cmd["x"]:
                self.cursor_x = int(cmd["x"]["absolute"])
            if "y" in cmd and isinstance(cmd["y"], dict) and "absolute" in cmd["y"]:
                self.cursor_y = int(cmd["y"]["absolute"])
            self.clicks.append((self.cursor_x, self.cursor_y))
            print(f"  [SANDBOX] click ({cmd.get('button', 'left')}) at ({self.cursor_x}, {self.cursor_y})", flush=True)
            if self.step == 1 and 160 <= self.cursor_x <= 460 and 290 <= self.cursor_y <= 430:
                self.step = 2
                print("  [SANDBOX] >>> STEP 1 BUTTON HIT! Transitioned to STEP 2! <<<", flush=True)
            elif self.step == 2 and 800 <= self.cursor_x <= 1120 and 410 <= self.cursor_y <= 550:
                self.step = 3
                print("  [SANDBOX] >>> STEP 2 BUTTON HIT! Transitioned to STEP 3 (COMPLETE)! <<<", flush=True)
            return "succeeded", None

        if ctype == "computer.press":
            ch = cmd.get("character") or cmd.get("key") or ""
            if len(ch) == 1:
                self.typed_text += ch
            print(f"  [SANDBOX] press {cmd}", flush=True)
            return "succeeded", None

        if ctype == "computer.sleep":
            dur = float(cmd.get("duration") or cmd.get("seconds") or (cmd.get("ms", 100) / 1000.0))
            await asyncio.sleep(min(dur, 2.0))
            return "succeeded", None

        if ctype in ("computer.stop", "computer.hangup", "computer.release", "computer.wait"):
            return "succeeded", None
        print(f"  [SANDBOX] unhandled/noop command: {cmd}", flush=True)
        return "succeeded", None


# Linux evdev keycodes for `ydotool key` (works across Wayland, XWayland, and Hyprland binds)
EVDEV_KEYCODES: dict[str, int] = {
    "escape": 1,
    "esc": 1,
    "1": 2,
    "2": 3,
    "3": 4,
    "4": 5,
    "5": 6,
    "6": 7,
    "7": 8,
    "8": 9,
    "9": 10,
    "0": 11,
    "-": 12,
    "minus": 12,
    "=": 13,
    "equal": 13,
    "backspace": 14,
    "tab": 15,
    "q": 16,
    "w": 17,
    "e": 18,
    "r": 19,
    "t": 20,
    "y": 21,
    "u": 22,
    "i": 23,
    "o": 24,
    "p": 25,
    "[": 26,
    "left_bracket": 26,
    "]": 27,
    "right_bracket": 27,
    "enter": 28,
    "return": 28,
    "ctrl": 29,
    "control": 29,
    "cmd": 29,  # Map macOS Cmd -> Linux Ctrl for browser/app shortcuts
    "command": 29,
    "a": 30,
    "s": 31,
    "d": 32,
    "f": 33,
    "g": 34,
    "h": 35,
    "j": 36,
    "k": 37,
    "l": 38,
    ";": 39,
    "semicolon": 39,
    "'": 40,
    "apostrophe": 40,
    "`": 41,
    "grave": 41,
    "shift": 42,
    "\\": 43,
    "backslash": 43,
    "z": 44,
    "x": 45,
    "c": 46,
    "v": 47,
    "b": 48,
    "n": 49,
    "m": 50,
    ",": 51,
    "comma": 51,
    ".": 52,
    "period": 52,
    "/": 53,
    "slash": 53,
    "right_shift": 54,
    "alt": 56,
    "option": 56,
    "space": 57,
    " ": 57,
    "f1": 59,
    "f2": 60,
    "f3": 61,
    "f4": 62,
    "f5": 63,
    "f6": 64,
    "f7": 65,
    "f8": 66,
    "f9": 67,
    "f10": 68,
    "f11": 87,
    "f12": 88,
    "right_ctrl": 97,
    "right_control": 97,
    "right_alt": 100,
    "right_option": 100,
    "home": 102,
    "up": 103,
    "pageup": 104,
    "page_up": 104,
    "left": 105,
    "right": 106,
    "end": 107,
    "down": 108,
    "pagedown": 109,
    "page_down": 109,
    "delete": 111,
    "super": 125,
    "meta": 125,
    "logo": 125,
}

DRAWING_SHORT_TYPES = {
    "box",
    "rect",
    "fill",
    "line",
    "circle",
    "arc",
    "angle",
    "polyline",
    "platter",
    "label",
    "clear",
    "ink",
    "pen2",
    "pen3",
    "pen4",
    "pen5",
    "pen6",
    "pen7",
    "eraser",
    "text1",
}


class WaylandOverlayClient:
    """Spawns the click-through GTK3+gtk-layer-shell overlay subprocess if available."""

    def __init__(self, stream_w: int, stream_h: int, monitor_point: tuple[int, int] | None = None):
        self.proc: Optional[subprocess.Popen[str]] = None
        self._lock = threading.Lock()
        if not os.environ.get("WAYLAND_DISPLAY"):
            return
        try:
            self.proc = subprocess.Popen(
                [
                    os.sys.executable,
                    "-m",
                    "freefall.overlay",
                    "--stream-width",
                    str(stream_w),
                    "--stream-height",
                    str(stream_h),
                    *(["--monitor-point", *map(str, monitor_point)] if monitor_point else []),
                ],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                text=True,
            )
            if self._read_reply(4) != "ready":
                raise RuntimeError("overlay did not initialize")
            print(f"[OVERLAY] Started Wayland layer-shell overlay (pid={self.proc.pid})", flush=True)
        except Exception as e:
            print(f"[OVERLAY] Unavailable: {e}", flush=True)
            self.close()

    def _read_reply(self, timeout: float) -> str:
        assert self.proc and self.proc.stdout
        if not select.select([self.proc.stdout], [], [], timeout)[0]:
            self.proc.kill()
            raise TimeoutError("overlay did not respond")
        return self.proc.stdout.readline().strip()

    def send(self, payload: dict[str, Any]) -> bool:
        with self._lock:
            if not self.proc or self.proc.poll() is not None or not self.proc.stdin:
                return False
            try:
                self.proc.stdin.write(json.dumps(payload) + "\n")
                self.proc.stdin.flush()
                return payload["op"] == "quit" or self._read_reply(1) == "ok"
            except OSError as e:
                print(f"[OVERLAY] {e}", flush=True)
                return False

    def close(self) -> None:
        if not self.proc:
            return
        self.send({"op": "quit"})
        try:
            self.proc.wait(timeout=1.5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        if self.proc.stdin:
            self.proc.stdin.close()
        if self.proc.stdout:
            self.proc.stdout.close()
        self.proc = None


class LinuxDesktopBackend(BaseBackend):
    """
    Real Linux desktop backend: captures screen via grim (Wayland),
    executes input via hyprctl + ydotool (/dev/uinput) + wtype, and renders
    Skydive annotations/labels onto a transparent click-through Wayland overlay.
    """

    def __init__(self, width: int = 1280, height: int = 720, dry_run: bool = True, enable_overlay: bool = True):
        self.dry_run = dry_run
        self.wayland = bool(os.environ.get("WAYLAND_DISPLAY")) and shutil.which("grim") is not None
        self.hyprland = bool(os.environ.get("HYPRLAND_INSTANCE_SIGNATURE")) and shutil.which("hyprctl") is not None
        self.sway = bool(os.environ.get("SWAYSOCK")) and not self.hyprland
        self.devices: VirtualInput | None = None
        self.held_buttons: set[str] = set()
        self.launcher: subprocess.Popen[bytes] | None = None
        self._legacy_dispatch = False
        self._dms_launcher = False
        self.output_name: Optional[str] = None
        self.offset_x = 0
        self.offset_y = 0
        self.screen_w = width
        self.screen_h = height
        self.width = width
        self.height = height
        self.cursor_x = width // 2
        self.cursor_y = height // 2
        self.held_modifiers: list[str] = []

        self.ydotool_env = os.environ.copy()
        if "YDOTOOL_SOCKET" not in self.ydotool_env and os.path.exists("/run/ydotoold/socket"):
            self.ydotool_env["YDOTOOL_SOCKET"] = "/run/ydotoold/socket"

        if self.hyprland:
            self._detect_hyprland_monitor()

        monitor_point = (self.offset_x + self.screen_w // 2, self.offset_y + self.screen_h // 2)
        self.overlay = (
            WaylandOverlayClient(self.width, self.height, monitor_point if self.output_name else None)
            if (enable_overlay and self.wayland)
            else None
        )
        self.supports_ink = bool(self.overlay and self.overlay.proc)

        self.platform_hint = f"{self.width}x{self.height} Linux desktop"
        if not self.dry_run:
            self.platform_hint += (
                ". Use Ctrl for app shortcuts. To open an installed application, use hotkey spotlight "
                "to open the app launcher, type the application name with text, then press enter. "
                "Check the screen for the resulting window"
            )
        self._cancel_input = threading.Event()

    def _check_input(self) -> None:
        if self._cancel_input.is_set():
            raise InterruptedError("Input canceled")

    async def _input_job(self, fn, *args):
        # asyncio cancellation alone cannot stop a thread that is typing a multi-line command.
        job = asyncio.create_task(asyncio.to_thread(fn, *args))
        try:
            return await asyncio.shield(job)
        except asyncio.CancelledError:
            self._cancel_input.set()
            try:
                await asyncio.gather(job, return_exceptions=True)
            finally:
                self._cancel_input.clear()
            raise

    def close(self) -> None:
        self.reset_input()
        if self.overlay:
            self.overlay.close()

    def reset_input(self) -> None:
        for button in self.held_buttons.copy():
            try:
                self._button(button, False)
            except (OSError, subprocess.SubprocessError) as exc:
                print(f"[INPUT] Failed to release {button}: {exc}", flush=True)
        self.held_buttons.clear()
        if self.devices:
            self.devices.close()
            self.devices = None
        self.held_modifiers.clear()
        self._dms_launcher = False
        if self.launcher and self.launcher.poll() is None:
            self.launcher.terminate()
            try:
                self.launcher.wait(timeout=1)
            except subprocess.TimeoutExpired:
                self.launcher.kill()
                self.launcher.wait()
        self.launcher = None

    def set_status(self, text: str, tone: str = "info") -> None:
        if self.overlay:
            self.overlay.send({"op": "status", "text": text, "tone": tone})

    def _detect_hyprland_monitor(self) -> None:
        try:
            raw = subprocess.check_output(["hyprctl", "monitors", "-j"], stderr=subprocess.DEVNULL, timeout=1.5)
            monitors = json.loads(raw)
            mon = next((m for m in monitors if m.get("focused")), monitors[0] if monitors else None)
            if mon:
                self.output_name = mon.get("name")
                scale = float(mon.get("scale") or 1.0)
                self.screen_w = int(round(mon["width"] / scale))
                self.screen_h = int(round(mon["height"] / scale))
                self.offset_x = int(mon.get("x", 0))
                self.offset_y = int(mon.get("y", 0))
                target_h = 720
                target_w = int(round(self.screen_w * (target_h / self.screen_h)))
                self.width = target_w + (target_w % 2)
                self.height = target_h + (target_h % 2)
                self.cursor_x = self.width // 2
                self.cursor_y = self.height // 2
                print(
                    f"[LINUX] Hyprland monitor {self.output_name}: "
                    f"{self.screen_w}x{self.screen_h}+{self.offset_x}+{self.offset_y} "
                    f"-> stream {self.width}x{self.height}",
                    flush=True,
                )
        except Exception as e:
            print(f"[LINUX] Monitor detect fallback: {e}", flush=True)

    def render_jpeg(self) -> bytes:
        if not self.wayland:
            raise OSError("Wayland display and grim are required for Linux capture")
        cmd = ["grim", "-c", "-t", "jpeg", "-q", "75"]
        if self.output_name:
            cmd.extend(["-o", self.output_name])
        raw = subprocess.check_output([*cmd, "-"], stderr=subprocess.DEVNULL, timeout=1.5)
        with Image.open(io.BytesIO(raw)) as img:
            if not self.hyprland:
                self.screen_w, self.screen_h = img.size
            if img.size == (self.width, self.height):
                return raw
            buf = io.BytesIO()
            img.resize((self.width, self.height), Image.Resampling.BILINEAR).save(buf, format="JPEG", quality=80)
            return buf.getvalue()

    def _scale(self, x: int, y: int) -> tuple[int, int]:
        sx = self.offset_x + int(round(x * self.screen_w / self.width))
        sy = self.offset_y + int(round(y * self.screen_h / self.height))
        return sx, sy

    def _run(self, argv: list[str], env: Optional[dict[str, str]] = None) -> str:
        result = subprocess.run(
            argv, env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=3.0, check=True, text=True
        )
        return result.stdout.strip()

    def _dispatch(self, expression: str, *legacy: str) -> None:
        if not self._legacy_dispatch:
            try:
                self._run(["hyprctl", "dispatch", expression])
                return
            except subprocess.CalledProcessError:
                pass
        self._run(["hyprctl", "dispatch", *legacy])
        self._legacy_dispatch = True

    def _move_cursor(self, x: int, y: int) -> None:
        self.cursor_x = max(0, min(self.width - 1, x))
        self.cursor_y = max(0, min(self.height - 1, y))
        sx, sy = self._scale(self.cursor_x, self.cursor_y)
        if self.devices:
            self.devices.send("move", x=self.cursor_x, y=self.cursor_y, width=self.width, height=self.height)
        elif self.hyprland:
            self._dispatch(f"hl.dsp.cursor.move({{x={sx},y={sy}}})", "movecursor", str(sx), str(sy))
        elif self.sway:
            self._run(["swaymsg", "seat", "seat0", "cursor", "set", str(sx), str(sy)])
        elif self.wayland and shutil.which("ydotool"):
            self._run(["ydotool", "mousemove", "--absolute", "-x", str(sx), "-y", str(sy)], env=self.ydotool_env)
        elif shutil.which("xdotool"):
            self._run(["xdotool", "mousemove", str(sx), str(sy)])
        else:
            raise OSError("No pointer backend available")

    def _button(self, button: str, down: bool) -> None:
        code = BUTTONS[button]
        if self.devices:
            self.devices.send("button", code=code, down=down)
        elif self.sway:
            name = {"left": "button1", "right": "button3", "middle": "button2"}[button]
            self._run(["swaymsg", "seat", "seat0", "cursor", "press" if down else "release", name])
        elif self.wayland:
            self._ydotool("click", hex((0x40 if down else 0x80) + code - 272))
        elif shutil.which("xdotool"):
            self._run(
                ["xdotool", "mousedown" if down else "mouseup", {"left": "1", "middle": "2", "right": "3"}[button]]
            )
        else:
            raise OSError("No pointer backend available")
        if down:
            self.held_buttons.add(button)
        else:
            self.held_buttons.discard(button)

    def _ydotool(self, *args: str) -> None:
        if self.sway:
            raise OSError("Global input is disabled for Sway")
        self._run(["ydotool", *args], env=self.ydotool_env)

    def _type_text(self, text: str) -> None:
        if not text:
            return
        if self._dms_launcher:
            self._wait_for_launcher()
        # Split on newlines/tabs so enter/tab become real key presses instead of raw control chars
        lines = text.replace("\r\n", "\n").replace("\r", "\n").split("\n")
        for idx, line in enumerate(lines):
            parts = line.split("\t")
            for pidx, part in enumerate(parts):
                self._check_input()
                if part:
                    if self.sway or (self.wayland and shutil.which("wtype")):
                        # Allow the compositor to attach the virtual keyboard before its first keystroke.
                        self._run(["wtype", "-s", "45", "--", part])
                    elif shutil.which("ydotool"):
                        self._ydotool("type", "--key-delay", "1", "--", part)
                    elif shutil.which("xdotool"):
                        self._run(["xdotool", "type", "--clearmodifiers", "--", part])
                    else:
                        raise OSError("No typing backend available")
                self._check_input()
                if pidx < len(parts) - 1:
                    self._press_key_with_mods("tab", [])
            self._check_input()
            if idx < len(lines) - 1:
                self._press_key_with_mods("enter", [])

    def _with_held_modifiers(self, fn: Any) -> None:
        mod_codes = [EVDEV_KEYCODES[m.lower()] for m in self.held_modifiers if m.lower() in EVDEV_KEYCODES]
        if mod_codes and self.wayland and not self.sway and shutil.which("ydotool"):
            self._ydotool("key", *[f"{mc}:1" for mc in mod_codes])
            try:
                fn()
            finally:
                self._ydotool("key", *[f"{mc}:0" for mc in reversed(mod_codes)])
        else:
            fn()

    def _inspect_desktop(self) -> str:
        info = [f"display={self.screen_w}x{self.screen_h}", f"stream={self.width}x{self.height}"]
        if self.hyprland:
            try:
                raw = subprocess.check_output(["hyprctl", "activewindow", "-j"], stderr=subprocess.DEVNULL, timeout=1.5)
                win = json.loads(raw)
                if win:
                    info.append(f"active_class={win.get('class', '')}")
                    info.append(f"active_title={win.get('title', '')}")
            except Exception:
                pass
        return "; ".join(info)

    def _press_key_with_mods(self, key_or_char: str, mods: list[str]) -> None:
        # Use kernel uinput (`ydotool key`) whenever modifiers are held or it's a named key
        # so shortcuts work across Wayland apps, XWayland, and Hyprland keybinds.
        lower = key_or_char.lower()
        if self._dms_launcher and lower in ("enter", "return", "escape", "esc"):
            if lower in ("enter", "return"):
                self._wait_for_launcher(require_match=True)
            self._dms_launcher = False
        self._check_input()
        code = EVDEV_KEYCODES.get(lower)
        if self.devices:
            shifted = key_or_char in SHIFTED or (len(key_or_char) == 1 and key_or_char.isupper())
            code = EVDEV_KEYCODES.get(SHIFTED.get(key_or_char, lower))
            if code is not None:
                self.devices.send("press", code=code, mods=modifier_mask(mods) | int(shifted))
                return
        if (
            not self.sway
            and code is not None
            and (mods or len(key_or_char) > 1 or lower == " ")
            and shutil.which("ydotool")
        ):
            seq: list[str] = []
            mod_codes = [EVDEV_KEYCODES[m.lower()] for m in mods if m.lower() in EVDEV_KEYCODES]
            for mc in mod_codes:
                seq.append(f"{mc}:1")
            seq.extend([f"{code}:1", f"{code}:0"])
            for mc in reversed(mod_codes):
                seq.append(f"{mc}:0")
            self._ydotool("key", *seq)
            return
        if not mods and len(key_or_char) == 1:
            self._type_text(key_or_char)
            return
        key_name = {
            "enter": "Return",
            "return": "Return",
            "esc": "Escape",
            "backspace": "BackSpace",
            "pageup": "Page_Up",
            "pagedown": "Page_Down",
            "space": "space",
            " ": "space",
        }.get(lower, lower.capitalize() if len(lower) > 1 else lower)
        args = ["wtype", "-s", "45"]
        for mod in mods:
            args.extend(["-M", {"cmd": "ctrl", "option": "alt", "super": "logo"}.get(mod.lower(), mod.lower())])
        self._run([*args, "-k", key_name])

    def _wait_for_launcher(self, require_match: bool = False) -> None:
        deadline = time.monotonic() + 1.5
        while True:
            self._check_input()
            try:
                status = json.loads(self._run(["dms", "ipc", "call", "island", "status"]))
            except (subprocess.CalledProcessError, json.JSONDecodeError):
                status = {}
            if "launcherInputFocused" not in status:
                time.sleep(0.18)
                return
            if status["launcherInputFocused"] and (not require_match or status.get("launcherResultCount", 0)):
                return
            if time.monotonic() >= deadline:
                raise TimeoutError("No focused launcher result" if require_match else "Launcher did not gain focus")
            time.sleep(0.05)

    def _open_launcher(self) -> None:
        if self.launcher and self.launcher.poll() is None:
            return
        if self.hyprland and shutil.which("dms"):
            try:
                self._run(["dms", "ipc", "call", "launcher", "open"])
                self._dms_launcher = True
                self._wait_for_launcher()
                return
            except (OSError, subprocess.SubprocessError):
                self._dms_launcher = False
                print("[LAUNCHER] DMS unavailable, trying a standalone launcher", flush=True)
        launchers = [
            ["fuzzel", "--prompt=Open app: ", "--no-exit-on-keyboard-focus-loss"],
            ["rofi", "-show", "drun"],
            ["wofi", "--show", "drun"],
        ]
        for argv in launchers:
            self._check_input()
            if not shutil.which(argv[0]):
                continue
            self.launcher = subprocess.Popen(argv, stdout=subprocess.DEVNULL)
            try:
                self.launcher.wait(timeout=0.20)
            except subprocess.TimeoutExpired:
                return
        raise OSError("No application launcher started")

    def _trigger_symbolic_hotkey(self, name: str) -> None:
        n = name.lower()
        if n in ("spotlight", "spotlight_window"):
            self._open_launcher()
        elif n == "show_desktop" and self.hyprland:
            self._dispatch("hl.dsp.workspace.toggle_special()", "togglespecialworkspace")
        elif n in ("space_left", "space_right") and self.hyprland:
            target = "e-1" if n == "space_left" else "e+1"
            self._dispatch(f'hl.dsp.focus({{workspace="{target}"}})', "workspace", target)
        else:
            raise ValueError(f"Unsupported hotkey: {name}")

    async def execute_command(self, cmd: dict[str, Any]) -> tuple[str, Optional[str]]:
        ctype = str(cmd.get("type") or "")
        short = ctype.split(".")[-1].lower()

        # Route drawing/annotation commands directly to the Wayland overlay (works in both dry-run and live)
        if ctype.startswith(("annotation.", "drawing.", "annotations.")) or short in DRAWING_SHORT_TYPES:
            print(f"  [OVERLAY DRAW] {json.dumps(cmd)}", flush=True)
            if not self.overlay or self.overlay.send({"op": "draw", "cmd": cmd}) is False:
                return "failed", "Overlay unavailable or drawing rejected"
            return "succeeded", None

        if self.dry_run:
            print(f"  [LINUX DRY-RUN] {json.dumps(cmd)}", flush=True)
            return "succeeded", None

        print(f"  [LINUX LIVE] {json.dumps(cmd)}", flush=True)

        if self.sway and self.devices is None and shutil.which("freefall-wayland"):
            self.devices = VirtualInput()

        if ctype == "computer.move":
            x_obj = cmd.get("x", {})
            y_obj = cmd.get("y", {})
            nx = int(x_obj["absolute"]) if "absolute" in x_obj else self.cursor_x + int(x_obj.get("relative", 0))
            ny = int(y_obj["absolute"]) if "absolute" in y_obj else self.cursor_y + int(y_obj.get("relative", 0))
            await self._input_job(self._move_cursor, nx, ny)
        elif ctype == "computer.click":
            self._dms_launcher = False
            if isinstance(cmd.get("x"), dict) and isinstance(cmd.get("y"), dict):
                if "absolute" in cmd["x"] and "absolute" in cmd["y"]:
                    await self._input_job(self._move_cursor, int(cmd["x"]["absolute"]), int(cmd["y"]["absolute"]))
            btn = cmd.get("button", "left")
            count = int(cmd.get("count") or cmd.get("clicks") or 1)
            if not 1 <= count <= 3:
                raise ValueError("Invalid click count")

            def do_click() -> None:
                for _ in range(count):
                    self._check_input()
                    self._button(btn, True)
                    self._button(btn, False)

            await self._input_job(self._with_held_modifiers, do_click)
        elif ctype == "computer.text":
            txt = str(cmd.get("text") or "")
            await self._input_job(self._type_text, txt)
        elif ctype == "computer.drag":
            frm = cmd.get("from") or {}
            to = cmd.get("to") or cmd
            if "x" not in to and "y" not in to:
                await self._input_job(self._button, cmd.get("button", "left"), True)
                return "succeeded", None
            if "x" in frm and "y" in frm:
                fx = int(frm["x"]["absolute"]) if isinstance(frm["x"], dict) else int(frm["x"])
                fy = int(frm["y"]["absolute"]) if isinstance(frm["y"], dict) else int(frm["y"])
                await self._input_job(self._move_cursor, fx, fy)

            def target(value, start):
                if isinstance(value, dict):
                    return int(value["absolute"]) if "absolute" in value else start + int(value["relative"])
                return int(value)

            x, y = self.cursor_x, self.cursor_y
            tx, ty = target(to["x"], x), target(to["y"], y)
            button = cmd.get("button", "left")
            await self._input_job(self._button, button, True)
            try:
                for i in range(1, 9):
                    await asyncio.sleep(0.015)
                    await self._input_job(self._move_cursor, round(x + (tx - x) * i / 8), round(y + (ty - y) * i / 8))
            finally:
                await self._input_job(self._button, button, False)
        elif ctype == "computer.scroll":
            dx = int(round(float(cmd.get("dx") or cmd.get("delta_x") or 0)))
            dy = int(round(float(cmd.get("dy") or cmd.get("delta_y") or cmd.get("y") or 0)))
            if self.wayland:

                def ticks(distance: int) -> int:
                    if not distance:
                        return 0
                    count = min(10, max(1, round(abs(distance) / 40)))
                    return count if distance > 0 else -count

                wx, wy = ticks(dx), ticks(dy)
                if self.devices:
                    # Skydive sends negative Y for down. Wayland uses positive axis values for down.
                    self.devices.send("scroll", dx=-wx, dy=-wy)
                else:
                    await self._input_job(
                        self._with_held_modifiers,
                        lambda: self._ydotool("mousemove", "-w", "--", str(wx), str(wy)),
                    )
            else:
                return "failed", "No scrolling backend"
        elif ctype == "computer.hold":
            key = cmd.get("key") or cmd.get("button")
            if key:
                if key in BUTTONS:
                    await self._input_job(self._button, key, True)
                elif key not in self.held_modifiers:
                    if self.devices:
                        self.devices.send("modifiers", mods=modifier_mask([*self.held_modifiers, key]))
                    self.held_modifiers.append(key)
        elif ctype == "computer.release":
            key = cmd.get("key") or cmd.get("button")
            if key in BUTTONS:
                await self._input_job(self._button, key, False)
            elif key and key in self.held_modifiers:
                self.held_modifiers.remove(key)
            elif not key:
                for button in self.held_buttons.copy():
                    await self._input_job(self._button, button, False)
                self.held_modifiers.clear()
            if self.devices:
                self.devices.send("modifiers", mods=modifier_mask(self.held_modifiers))
        elif ctype == "computer.press":
            target = cmd.get("character") or cmd.get("key") or ""
            if target:
                await self._input_job(self._press_key_with_mods, target, list(self.held_modifiers))
        elif ctype == "computer.hotkey":
            if cmd.get("name"):
                await self._input_job(self._trigger_symbolic_hotkey, str(cmd["name"]))
            else:
                keys = cmd.get("keys") or []
                if isinstance(keys, list) and keys:
                    await self._input_job(self._press_key_with_mods, str(keys[-1]), [str(k) for k in keys[:-1]])
        elif ctype == "computer.sleep":
            dur = float(cmd.get("duration") or cmd.get("seconds") or (cmd.get("ms", 100) / 1000.0))
            await asyncio.sleep(min(max(0.0, dur), 2.0))
        elif ctype == "computer.wait":
            dur = float(cmd.get("ms", 250)) / 1000.0
            await asyncio.sleep(min(max(0.0, dur), 2.0))
        elif ctype == "computer.inspect":
            out = await self._input_job(self._inspect_desktop)
            return "succeeded", out
        elif ctype == "computer.confirm":
            title = str(cmd.get("title") or cmd.get("text") or "Action confirmation requested")
            self.set_status(f"Confirm: {title}", tone="warn")
            return "failed", "Human confirmation required"
        elif ctype == "computer.confirm.cancel":
            self.set_status("")
        elif ctype not in ("computer.stop", "computer.hangup"):
            return "failed", f"Unsupported command: {ctype}"
        return "succeeded", None


class AndroidAdbBackend(BaseBackend):
    """
    Android backend over ADB: captures via `adb exec-out screencap -p` and injects
    input via `adb shell input tap/swipe/text/keyevent`.
    """

    def __init__(self, width: int = 540, height: int = 1200, dry_run: bool = True):
        self.width = width
        self.height = height
        self.dry_run = dry_run
        self.dev_w = width
        self.dev_h = height
        self.cursor_x = width // 2
        self.cursor_y = height // 2
        self.platform_hint = f"{width}x{height} Android touchscreen device (single-tap/swipe UI, no macOS menu bar)"
        self._last_jpeg = self._placeholder()

    def _placeholder(self) -> bytes:
        img = Image.new("RGB", (self.width, self.height), (16, 18, 22))
        buf = io.BytesIO()
        img.save(buf, format="JPEG", quality=75)
        return buf.getvalue()

    def render_jpeg(self) -> bytes:
        try:
            raw_png = subprocess.check_output(
                ["adb", "exec-out", "screencap", "-p"], stderr=subprocess.DEVNULL, timeout=3.0
            )
            img = Image.open(io.BytesIO(raw_png)).convert("RGB")
            self.dev_w, self.dev_h = img.size
            img = img.resize((self.width, self.height), Image.Resampling.BILINEAR)
            buf = io.BytesIO()
            img.save(buf, format="JPEG", quality=80)
            self._last_jpeg = buf.getvalue()
        except Exception as e:
            print(f"  [ADB CAPTURE WARN] {e}", flush=True)
        return self._last_jpeg

    async def execute_command(self, cmd: dict[str, Any]) -> tuple[str, Optional[str]]:
        ctype = cmd.get("type", "")
        if ctype == "computer.move":
            if "absolute" in cmd.get("x", {}):
                self.cursor_x = int(cmd["x"]["absolute"])
            if "absolute" in cmd.get("y", {}):
                self.cursor_y = int(cmd["y"]["absolute"])
            return "succeeded", None
        if self.dry_run:
            print(f"  [ADB DRY-RUN] {json.dumps(cmd)}", flush=True)
            return "succeeded", None
        if ctype == "computer.click":
            dx = int(self.cursor_x * self.dev_w / self.width)
            dy = int(self.cursor_y * self.dev_h / self.height)
            subprocess.run(["adb", "shell", "input", "tap", str(dx), str(dy)], check=False)
        elif ctype == "computer.press" and cmd.get("character"):
            subprocess.run(["adb", "shell", "input", "text", cmd["character"]], check=False)
        return "succeeded", None


# ---------------------------------------------------------------------------
# Browser WebRTC Host Page (runs inside Chrome / headless Chrome)
# ---------------------------------------------------------------------------


def build_html(
    width: int,
    height: int,
    use_mic: bool,
    auto_connect: bool = True,
    *,
    mode: str = "sandbox",
    live_input: bool = False,
    ink_enabled: bool = True,
) -> str:
    init_status = "Connecting..." if auto_connect else "Disconnected (click Connect to start)"
    target = {"sandbox": "Sandbox", "linux": "Linux desktop", "android": "Android"}[mode]
    if mode != "sandbox":
        target += " · " + ("Live input" if live_input else "Overlays only" if ink_enabled else "Input disabled")
    return (
        files("freefall")
        .joinpath("ui.html")
        .read_text(encoding="utf-8")
        .replace("@WIDTH@", str(width))
        .replace("@HEIGHT@", str(height))
        .replace("@MIC@", json.dumps(use_mic))
        .replace("@AUTO@", json.dumps(auto_connect))
        .replace("@TARGET@", target)
        .replace("@INK@", "" if ink_enabled else "disabled")
        .replace("@PREVIEW@", "hidden" if mode == "linux" else "")
        .replace("@STATUS@", init_status)
    )


# Main Server & Event Loop
# ---------------------------------------------------------------------------


def build_session(backend: BaseBackend, prompt: str, reasoning_effort: str) -> dict[str, Any]:
    view_only = isinstance(backend, LinuxDesktopBackend) and backend.dry_run and backend.supports_ink
    context = (
        f"You are {'viewing' if view_only else 'controlling'} a {backend.platform_hint}. "
        f"Click coordinates are in image pixels (0..{backend.width}, 0..{backend.height}). "
        "There is no macOS menu bar. When the task is complete, wait for further instructions. "
        "Use hangup only when asked to end the session."
    )
    session_obj: dict[str, Any] = {
        "type": "skydive",
        "computer": {
            "platform": "macos",
            "command_extensions": ["hangup"],
            "reasoning_effort": reasoning_effort,
            "timing": {
                "sleep_mode": "relative",
                "client_monotonic": True,
                "client_action_freshness": True,
            },
        },
        "context": context,
    }
    if backend.supports_ink:
        session_obj["computer"]["drawing"] = {"supported": ["ink", "annotations.clear"]}
        session_obj["context"] += (
            " Enabled drawing tools: pen, pen2, pen3, pen4, pen5, pen6, pen7, text1, eraser. "
            "Use pen for outlines and boxes, and text1 for visible labels. "
            "Answer spoken or typed questions on screen with a brief, readable text1 ink reply. "
            "Leave room for the reply and keep it visible until the next request. "
            "Use text for typing into an app only."
        )
        if view_only:
            session_obj["context"] += (
                " This desktop is view-only with overlays. Do not type, click, or open apps. "
                "If asked how to do something, point out the relevant controls with ink and explain with text1."
            )
    if prompt:
        session_obj["input"] = [
            {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": prompt}],
            }
        ]
    return session_obj


async def signal_offer(session: dict[str, Any], sdp: str) -> tuple[int, str]:
    access_token, account_id = load_codex_auth()
    headers = {
        "Authorization": f"Bearer {access_token}",
        "ChatGPT-Account-ID": account_id,
        "User-Agent": "Skydive/1.0 (macOS) SkydiveEvents/1",
        "OAI-Client-Version": "26.1213.1002518",
    }
    payload = {"session": session, "transport": {"type": "webrtc", "dcid": 0, "sdp": sdp}}
    async with ClientSession(timeout=ClientTimeout(total=20)) as http:
        async with http.post(
            "https://chatgpt.com/realtime/sd", json=payload, headers=headers, allow_redirects=False
        ) as reply:
            return reply.status, await reply.text()


def text_event(text: str) -> dict[str, str]:
    return {
        "event_id": f"evt_{uuid.uuid4().hex}",
        "type": "input.text.append",
        "text": text,
        "source": "typed",
        "submission_id": str(uuid.uuid4()),
    }


async def run_until_first(*coroutines) -> None:
    tasks = [asyncio.create_task(coro) for coro in coroutines]
    try:
        done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
        for task in done:
            task.result()
    finally:
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)


async def run_poc(args: argparse.Namespace) -> None:

    if args.mode == "sandbox":
        backend: BaseBackend = SandboxBackend()
    elif args.mode == "linux":
        backend = LinuxDesktopBackend(dry_run=not args.live_input, enable_overlay=not args.no_overlay)
    elif args.mode == "android":
        backend = AndroidAdbBackend(dry_run=not args.live_input)
    else:
        raise ValueError(f"Unknown mode: {args.mode}")

    trace_fp = (
        open(args.trace, "a", encoding="utf-8", opener=lambda path, flags: os.open(path, flags, 0o600))
        if args.trace
        else None
    )

    def write_trace(direction: str, payload: Any) -> None:
        if not trace_fp:
            return
        try:
            trace_fp.write(json.dumps({"ts": time.time(), "dir": direction, "event": payload}) + "\n")
            trace_fp.flush()
        except Exception:
            pass

    t_start = time.monotonic()
    finished = asyncio.Event()
    session_ready = asyncio.Event()
    steering_sent = False

    async def handle_index(_request: web.Request) -> web.Response:
        auto_connect = (not args.ui) or args.auto_connect
        return web.Response(
            text=build_html(
                backend.width,
                backend.height,
                use_mic=args.ui,
                auto_connect=auto_connect,
                mode=args.mode,
                live_input=args.live_input,
                ink_enabled=backend.supports_ink,
            ),
            content_type="text/html",
        )

    async def post_offer(sdp: str) -> tuple[int, str]:
        session = build_session(backend, args.prompt, args.reasoning_effort)
        write_trace(
            "start",
            {"mode": args.mode, "transport": args.transport, "prompt": args.prompt, "ink": backend.supports_ink},
        )
        status, text = await signal_offer(session, sdp)
        if 200 <= status < 300:
            answer = json.loads(text)["transport"]["sdp"]
            media = {}
            kind = ""
            for line in answer.splitlines():
                if line.startswith("m="):
                    kind = line[2:].split()[0]
                if line in ("a=sendrecv", "a=sendonly", "a=recvonly", "a=inactive"):
                    media[kind] = line[2:]
            print(f"[RTC] Server directions {media}", flush=True)
            write_trace("media", media)
        return status, text

    async def handle_offer(request: web.Request) -> web.Response:
        body = await request.json()
        status, text = await post_offer(body["sdp"])
        return web.Response(status=status, text=text, content_type="application/json")

    sessions = asyncio.Lock()
    active: web.WebSocketResponse | None = None

    async def handle_ws(request: web.Request) -> web.WebSocketResponse:
        nonlocal active
        if sessions.locked():
            raise web.HTTPConflict(text="freefall is already connected")
        async with sessions:
            ws = web.WebSocketResponse(heartbeat=10)
            await ws.prepare(request)
            active = ws
            session_ready.clear()
            try:
                async with asyncio.timeout(args.timeout if args.ui else None):
                    await exchange(BrowserPeer(ws))
            except TimeoutError:
                print(f"[TIMEOUT] Reached {args.timeout}s, disconnecting", flush=True)
                await ws.close(message=b"Session time limit reached")
            except RuntimeError as exc:
                print(f"[SESSION] {exc}", flush=True)
                await ws.close(code=1011, message=b"Session failed. Check freefall logs.")
            finally:
                active = None
                await ws.close()
            return ws

    async def shutdown(_app: web.Application) -> None:
        if active is not None:
            await active.close()

    async def exchange(peer: BrowserPeer | NativePeer) -> None:
        readback = Readback() if args.speak_labels else None
        capture_ready = asyncio.Event()

        async def push_frames() -> None:
            failures = 0
            while not finished.is_set():
                start = time.monotonic()
                try:
                    jpg = await asyncio.to_thread(backend.render_jpeg)
                except (OSError, subprocess.SubprocessError) as exc:
                    capture_ready.clear()
                    failures += 1
                    print(f"[CAPTURE] {exc}", flush=True)
                    if failures >= 3:
                        raise RuntimeError("Screen capture failed three times, disconnecting") from exc
                    await asyncio.sleep(0.15)
                    continue
                failures = 0
                await peer.send_bytes(jpg)
                capture_ready.set()
                await asyncio.sleep(max(0.0, 1.0 / args.fps - (time.monotonic() - start)))

        async def receive_events() -> None:
            nonlocal readback, steering_sent
            async for pkt in peer:
                kind = pkt.get("kind")
                if kind == "log":
                    print(pkt["message"], flush=True)
                    write_trace("ui", {"message": pkt["message"]})
                elif kind == "stats":
                    on_stats(pkt)
                elif kind == "dc_open":
                    write_trace("channel", {"state": "open"})
                elif kind == "fatal":
                    raise RuntimeError(pkt["message"])
                elif kind == "sent":
                    write_trace("out", pkt["event"])
                    if readback and pkt["event"]["type"] == "audio_clear":
                        await readback.stop()
                        readback = Readback()
                elif kind == "clear_overlay":
                    if hasattr(backend, "overlay") and backend.overlay:
                        backend.overlay.send({"op": "clear"})
                elif kind == "dc_closed":
                    break
                elif kind == "dc_recv":
                    raw = pkt["raw"]
                    ev = json.loads(raw)
                    write_trace("in", ev)
                    etype = ev.get("type")
                    dt = time.monotonic() - t_start
                    if etype == "session.created":
                        session_ready.set()
                        print(f"[{dt:5.2f}s] [SKYDIVE -> CLIENT] session.created: {raw}", flush=True)
                    elif etype != "telemetry.frame":
                        print(f"[{dt:5.2f}s] [SKYDIVE -> CLIENT] {etype}: {raw[:500]}", flush=True)

                    if etype == "session.closed":
                        if isinstance(peer, NativePeer) and str(ev.get("reason", "")).endswith("_error"):
                            raise RuntimeError(f"Skydive closed the session ({ev['reason']})")
                        break
                    if etype == "computer.label.updated":
                        lbl = str(ev.get("title") or ev.get("text") or ev.get("label") or "")
                        if hasattr(backend, "set_status"):
                            backend.set_status(lbl)
                    elif etype == "computer.safety.started":
                        if hasattr(backend, "set_status"):
                            backend.set_status("Safety check...", tone="warn")
                    elif etype == "computer.safety.finished":
                        outcome = str(ev.get("outcome") or "")
                        if hasattr(backend, "set_status"):
                            if outcome == "blocked":
                                expl = str(ev.get("explanation") or "Action blocked")
                                backend.set_status(f"Blocked: {expl}", tone="error")
                            else:
                                backend.set_status("")
                    elif etype == "annotations.clear" and backend.supports_ink:
                        await backend.execute_command({"type": "annotations.clear"})
                    elif etype == "computer.commands":
                        results = []
                        saw_stop = False
                        for upd in ev.get("updates", []):
                            if upd.get("op") != "ready":
                                continue
                            cmd = upd.get("command") or {}
                            cid = upd.get("command_id")
                            ctype = cmd.get("type", "")
                            if ctype in ("computer.stop", "computer.hangup"):
                                saw_stop = True
                            try:
                                if not capture_ready.is_set() and ctype not in ("computer.release", "computer.hangup"):
                                    status, out_text = "failed", "Waiting for a fresh screen capture"
                                else:
                                    status, out_text = await backend.execute_command(cmd)
                            except (ValueError, TypeError, KeyError, OSError, subprocess.SubprocessError) as exc:
                                status, out_text = "failed", type(exc).__name__
                            if status != "succeeded":
                                print(f"[COMMAND FAILED] {ctype}: {out_text}", flush=True)
                                await peer.send_json({"kind": "failed", "message": f"{ctype}: {out_text}"})
                            elif ctype == "computer.ink" and cmd.get("tool") == "text1":
                                if isinstance(peer, NativePeer):
                                    print(f"[SKYDIVE TEXT] {cmd.get('text', '')}", flush=True)
                                if readback:
                                    readback.add(str(cmd["text"]))
                            res_item: dict[str, Any] = {
                                "command_id": cid,
                                "status": status,
                                "timestamp": int((time.monotonic() - t_start) * 1_000_000),
                            }
                            if status != "succeeded":
                                res_item["code"] = "execution_failed"
                                write_trace("failure", {"command_id": cid, "message": out_text})
                            elif out_text is not None:
                                print(f"[COMMAND OUTPUT] {out_text}", flush=True)
                            results.append(res_item)

                        if results:
                            ack = {
                                "event_id": f"evt_{uuid.uuid4().hex}",
                                "type": "computer.command.results",
                                "results": results,
                                "held_modifiers": list(getattr(backend, "held_modifiers", [])),
                            }
                            write_trace("out", ack)
                            print(
                                f"[{time.monotonic() - t_start:5.2f}s] [CLIENT -> SKYDIVE] "
                                f"computer.command.results ({len(results)} cmds)",
                                flush=True,
                            )
                            await peer.send_json({"kind": "dc_send", "event": ack})

                        if (
                            args.steer_on_step2
                            and isinstance(backend, SandboxBackend)
                            and backend.step == 2
                            and not steering_sent
                        ):
                            steering_sent = True
                            steer_evt = text_event(args.steer_on_step2)
                            write_trace("out", steer_evt)
                            print(
                                f"[{time.monotonic() - t_start:5.2f}s] [CLIENT -> SKYDIVE] "
                                f"input.text.append: {args.steer_on_step2!r}",
                                flush=True,
                            )
                            await peer.send_json({"kind": "dc_send", "event": steer_evt})

                        if saw_stop or (
                            args.sandbox_task and isinstance(backend, SandboxBackend) and backend.step == 3
                        ):
                            print(
                                "[DONE] Session ended by model" if saw_stop else "[DONE] Both targets clicked",
                                flush=True,
                            )
                            await asyncio.sleep(0.25)
                            break

        async def check_startup() -> None:
            try:
                await asyncio.wait_for(session_ready.wait(), 8)
            except TimeoutError:
                raise RuntimeError("No session.created message within 8 seconds") from None
            await finished.wait()

        try:
            tasks = [push_frames(), receive_events()]
            if isinstance(peer, NativePeer):
                tasks.append(check_startup())
            if args.interactive:
                tasks.append(terminal(peer))
            await run_until_first(*tasks)
        except ConnectionResetError:
            print("[SESSION] Local transport closed", flush=True)
        finally:
            write_trace("end", {"transport": args.transport})
            if isinstance(backend, LinuxDesktopBackend):
                backend.reset_input()
            elif args.ui and isinstance(backend, SandboxBackend):
                with backend.ink_lock:
                    backend.ink.clear()
            if not args.ui:
                finished.set()
            if hasattr(backend, "overlay") and backend.overlay:
                backend.overlay.send({"op": "clear"})
                backend.overlay.send({"op": "status", "text": ""})
            if readback:
                await readback.stop()

    async def handle_overlay_test(_request: web.Request) -> web.Response:
        if not backend.supports_ink:
            return web.json_response({"ok": False, "reason": "Overlay unavailable"})
        x, y = backend.width // 2, backend.height // 2
        points = [[x - 180, y - 70], [x + 180, y - 70], [x + 180, y + 70], [x - 180, y + 70], [x - 180, y - 70]]
        for cmd in (
            {"tool": "pen", "points": points, "size": 4},
            {"tool": "text1", "points": [[x - 140, y - 18]], "size": 26, "text": "freefall Overlay OK"},
        ):
            result, reason = await backend.execute_command({"type": "computer.ink", "color": "cyan", **cmd})
            if result != "succeeded":
                return web.json_response({"ok": False, "reason": reason})
        return web.json_response({"ok": True})

    async def handle_overlay_clear(_request: web.Request) -> web.Response:
        if not backend.supports_ink:
            return web.json_response({"ok": False, "reason": "Overlay unavailable"})
        result, reason = await backend.execute_command({"type": "annotations.clear"})
        if isinstance(backend, LinuxDesktopBackend):
            backend.set_status("")
        return web.json_response({"ok": result == "succeeded", "reason": reason})

    async def handle_log(request: web.Request) -> web.Response:
        try:
            body = await request.json()
            msg = str(body.get("message") or "")
            if msg:
                print(msg, flush=True)
                write_trace("ui", {"message": msg})
        except Exception:
            pass
        return web.json_response({"ok": True})

    def on_stats(stats: dict[str, Any]) -> None:
        write_trace("stats", stats)
        print(
            f"[AUDIO] tx={stats['audio_tx']} peak={stats['tx_peak']} "
            f"rx={stats['audio_rx']} peak={stats['rx_peak']} samples={stats['rx_samples']}",
            flush=True,
        )

    async def terminal(peer: NativePeer) -> None:
        await session_ready.wait()
        print("[READY] Enter an instruction, /clear to erase drawings, or /quit to disconnect.", flush=True)
        reader = asyncio.StreamReader()
        pipe, _ = await asyncio.get_running_loop().connect_read_pipe(
            lambda: asyncio.StreamReaderProtocol(reader), os.fdopen(os.dup(sys.stdin.fileno()), "rb", buffering=0)
        )
        try:
            while line := await reader.readline():
                text = line.decode().strip()
                if text == "/quit":
                    break
                if text == "/clear":
                    if backend.supports_ink:
                        await backend.execute_command({"type": "annotations.clear"})
                    continue
                if text:
                    event = text_event(text)
                    write_trace("out", event)
                    await peer.send_json({"kind": "dc_send", "event": event})
        finally:
            pipe.close()

    async def run_native() -> None:
        audio = {"mic": args.mic, "play": args.play_audio, "input": args.audio_input, "output": args.audio_output}
        async with native_peer(audio, on_stats) as peer:
            status, text = await post_offer(await peer.offer())
            if not 200 <= status < 300:
                raise RuntimeError(f"Skydive offer failed (HTTP {status})")
            await peer.send_json({"kind": "answer", "sdp": json.loads(text)["transport"]["sdp"]})
            await exchange(peer)
            if not session_ready.is_set():
                raise RuntimeError("Connection closed before the session started")

    def close_backend() -> None:
        if hasattr(backend, "close"):
            backend.close()
        if trace_fp:
            trace_fp.close()

    if args.transport == "rust":
        try:
            await asyncio.wait_for(run_native(), args.timeout)
        except TimeoutError:
            if not session_ready.is_set():
                raise RuntimeError("Timed out before the session started") from None
            print(f"[TIMEOUT] Reached {args.timeout}s", flush=True)
        finally:
            close_backend()
        return

    @web.middleware
    async def local_only(request: web.Request, handler):
        if request.host not in {f"127.0.0.1:{port}", f"localhost:{port}"}:
            raise web.HTTPForbidden()
        if request.path != "/" and request.headers.get("Origin") != f"http://{request.host}":
            raise web.HTTPForbidden()
        if request.headers.get("Sec-Fetch-Site") == "cross-site":
            raise web.HTTPForbidden()
        response = await handler(request)
        response.headers["X-Frame-Options"] = "DENY"
        response.headers["Cache-Control"] = "no-store"
        return response

    app = web.Application(middlewares=[local_only])
    app.on_shutdown.append(shutdown)
    app.router.add_get("/", handle_index)
    app.router.add_post("/offer", handle_offer)
    app.router.add_post("/log", handle_log)
    app.router.add_post("/overlay/test", handle_overlay_test)
    app.router.add_post("/overlay/clear", handle_overlay_clear)
    app.router.add_get("/ws", handle_ws)

    runner = web.AppRunner(app, handler_cancellation=True)
    await runner.setup()
    site = web.TCPSite(runner, "127.0.0.1", args.port)
    await site.start()
    port = site._server.sockets[0].getsockname()[1]
    url = f"http://127.0.0.1:{port}/"
    print(f"[SERVER] freefall listening on {url} (mode={args.mode})", flush=True)

    profile = None
    try:
        if args.ui:
            print(f"[UI] Open {url} in Chrome and click Connect to start a live session.", flush=True)
            await finished.wait()
        else:
            chrome = shutil.which("google-chrome") or shutil.which("google-chrome-stable") or shutil.which("chromium")
            if not chrome:
                raise RuntimeError("No Chrome/Chromium binary found in PATH")
            profile = tempfile.TemporaryDirectory(prefix="freefall-chrome-", ignore_cleanup_errors=True)
            proc = subprocess.Popen(
                [
                    chrome,
                    "--headless=new",
                    f"--user-data-dir={profile.name}",
                    "--no-first-run",
                    "--password-store=basic",
                    "--mute-audio",
                    "--disable-background-networking",
                    "--autoplay-policy=no-user-gesture-required",
                    url,
                ],
                stdout=subprocess.DEVNULL,
                stderr=None,
            )
            try:
                await asyncio.wait_for(finished.wait(), timeout=args.timeout)
            except asyncio.TimeoutError:
                if not session_ready.is_set():
                    raise RuntimeError("Timed out before the session started") from None
                print(f"[TIMEOUT] Reached {args.timeout}s", flush=True)
            else:
                if not session_ready.is_set():
                    raise RuntimeError("Connection closed before the session started")
            finally:
                if proc:
                    proc.terminate()
                    try:
                        proc.wait(timeout=3)
                    except Exception:
                        proc.kill()
                        proc.wait()
    finally:
        if profile is not None:
            profile.cleanup()
        await runner.cleanup()
        close_backend()


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(prog="freefall", description="freefall — a Linux/Android WebRTC client for Skydive")
    p.add_argument("--probe", action="store_true", help="Check auth, usage quota, and Linux tools (no live session)")
    p.add_argument(
        "--transport",
        choices=["chrome", "rust"],
        help="WebRTC transport (defaults to Rust when available, Chrome for --ui)",
    )
    p.add_argument("--interactive", action="store_true", help="Send lines from stdin. /quit or EOF disconnects (Rust)")
    source = p.add_mutually_exclusive_group()
    source.add_argument("--mic", action="store_true", help="Send the default PulseAudio microphone with Rust")
    source.add_argument("--audio-input", metavar="WAV", help="Send 48 kHz mono PCM16 WAV once with Rust")
    p.add_argument("--audio-output", metavar="WAV", help="Record incoming WebRTC audio to a new WAV (Rust)")
    p.add_argument("--play-audio", action="store_true", help="Play incoming WebRTC audio via PulseAudio (Rust)")
    p.add_argument("--speak-labels", action="store_true", help="Read ink labels locally with eSpeak NG")
    p.add_argument("--mode", choices=["sandbox", "linux", "android"], default="sandbox")
    p.add_argument(
        "--prompt",
        default=None,
    )
    p.add_argument(
        "--steer-on-step2",
        default="",
        help="Optional mid-session input.text.append message to test when sandbox hits step 2",
    )
    p.add_argument("--reasoning-effort", default="low", choices=["none", "xlow", "low", "medium", "high"])
    p.add_argument("--fps", type=float, default=10.0)
    p.add_argument("--timeout", type=float, help="Session limit in seconds (default 35, unlimited in --ui)")
    p.add_argument("--port", type=int, default=0)
    p.add_argument(
        "--ui", action="store_true", help="Keep server open so you can open it in Chrome with real mic/audio"
    )
    p.add_argument(
        "--auto-connect",
        action="store_true",
        help="Auto-connect immediately on page load in --ui mode (default waits for Connect button click)",
    )
    p.add_argument(
        "--live-input",
        action="store_true",
        help="Actually inject mouse/keyboard events in linux/android modes (default is dry-run)",
    )
    p.add_argument(
        "--no-overlay",
        action="store_true",
        help="Disable the transparent Wayland layer-shell annotation overlay",
    )
    p.add_argument(
        "--trace",
        default="",
        help="Optional JSONL file path to record all DataChannel events for debugging",
    )
    args = p.parse_args(argv)
    if args.transport is None:
        args.transport = "rust" if not args.ui and shutil.which("freefall-rtc") else "chrome"
    if args.interactive and args.transport != "rust":
        p.error("--interactive requires --transport rust")
    if args.transport != "rust" and (args.mic or args.audio_input or args.audio_output or args.play_audio):
        p.error("Headless audio flags require --transport rust")
    if args.audio_output and os.path.exists(args.audio_output):
        p.error("Choose a new file for --audio-output")
    if (args.mic or args.play_audio) and not shutil.which("pacat"):
        p.error("Install pacat for microphone or speaker access")
    if args.speak_labels and not (shutil.which("espeak-ng") and shutil.which("pacat")):
        p.error("Local readback requires espeak-ng and pacat")
    args.sandbox_task = (
        args.prompt is None
        and args.mode == "sandbox"
        and not args.ui
        and not args.interactive
        and not args.steer_on_step2
        and not args.mic
        and not args.audio_input
    )
    if args.timeout is None and not args.ui:
        args.timeout = 35.0
    if not 0 < args.fps <= 30 or (args.timeout is not None and not 0 < args.timeout < float("inf")):
        p.error("Use a positive timeout and a frame rate between 0 and 30")
    if args.ui and args.transport == "rust":
        p.error("--ui requires --transport chrome")
    if args.transport == "rust" and not args.probe and not shutil.which("freefall-rtc"):
        p.error("freefall-rtc not found on PATH. Build it with just build-native or use the Nix package.")
    if args.prompt is None:
        args.prompt = (
            "Complete the on-screen task steps in order. Wait after ALL STEPS COMPLETE."
            if args.mode == "sandbox" and not args.ui and not args.interactive and not args.mic and not args.audio_input
            else ""
        )
    return args


def main() -> None:
    args = parse_args()
    if args.probe:
        raise SystemExit(probe_environment())
    try:
        asyncio.run(run_poc(args))
    except KeyboardInterrupt:
        pass
    except (OSError, RuntimeError, KeyError, ClientError, json.JSONDecodeError) as exc:
        raise SystemExit(f"freefall: {exc}") from None


if __name__ == "__main__":
    main()
