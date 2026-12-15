#!/usr/bin/env python3
"""
Skydive Linux PoC — Continuous WebRTC Video/Voice Computer-Use Client
for OpenAI Skydive (https://chatgpt.com/realtime/sd).

Architecture:
  - Python local server (127.0.0.1) handles Codex OAuth (~/.codex/auth.json),
    proxies the SDP offer/answer to https://chatgpt.com/realtime/sd, and runs a
    pluggable computer-use backend (sandbox | linux | android).
  - Chrome's native libwebrtc (headless or interactive UI tab) handles the
    WebRTC peer connection: H.264 video stream, bidirectional 48 kHz Opus voice,
    and pre-negotiated SCTP DataChannel (id=0, label="").
  - Local WebSocket (/ws) bridges frames (Backend -> WebRTC canvas) and
    Skydive events (computer.commands <-> computer.command.results, input.text.append).
"""

import argparse
import asyncio
import io
import json
import os
import shutil
import subprocess
import time
import urllib.error
import urllib.request
import uuid
from dataclasses import dataclass, field
from typing import Any, Optional

from aiohttp import web
from PIL import Image, ImageDraw


def load_codex_auth() -> tuple[str, str]:
    path = os.path.expanduser("~/.codex/auth.json")
    with open(path, "r", encoding="utf-8") as f:
        auth = json.load(f)
    tokens = auth["tokens"]
    return tokens["access_token"], tokens["account_id"]


# ---------------------------------------------------------------------------
# Pluggable Computer-Use Backends
# ---------------------------------------------------------------------------


class BaseBackend:
    width: int = 1280
    height: int = 720
    platform_hint: str = "Linux desktop"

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

    def render_jpeg(self) -> bytes:
        self.frame_no += 1
        img = Image.new("RGB", (self.width, self.height), (24, 28, 38))
        d = ImageDraw.Draw(img)

        # Top bar
        d.rectangle([0, 0, self.width, 44], fill=(15, 18, 25))
        d.text(
            (18, 14),
            f"Linux Skydive Continuous Loop Sandbox  |  Step {self.step}/3  |  frame={self.frame_no}",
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

        print(f"  [SANDBOX] unhandled/noop command: {cmd}", flush=True)
        return "succeeded", None


class LinuxDesktopBackend(BaseBackend):
    """
    Real Linux desktop backend: captures screen via grim (Wayland),
    and executes input via xdotool/ydotool (or dry-run logging if dry_run=True).
    """

    def __init__(self, width: int = 1280, height: int = 720, dry_run: bool = True):
        self.width = width
        self.height = height
        self.dry_run = dry_run
        self.screen_w = width
        self.screen_h = height
        self.wayland = bool(os.environ.get("WAYLAND_DISPLAY")) and shutil.which("grim") is not None
        self.platform_hint = f"{width}x{height} Linux desktop ({'Wayland' if self.wayland else 'X11'})"
        self._last_jpeg = self._placeholder()

    def _placeholder(self) -> bytes:
        img = Image.new("RGB", (self.width, self.height), (20, 20, 24))
        buf = io.BytesIO()
        img.save(buf, format="JPEG", quality=75)
        return buf.getvalue()

    def render_jpeg(self) -> bytes:
        try:
            if self.wayland:
                raw = subprocess.check_output(
                    ["grim", "-t", "jpeg", "-q", "75", "-"], stderr=subprocess.DEVNULL, timeout=1.5
                )
                img = Image.open(io.BytesIO(raw))
                self.screen_w, self.screen_h = img.size
                if img.size != (self.width, self.height):
                    img = img.resize((self.width, self.height), Image.Resampling.BILINEAR)
                    buf = io.BytesIO()
                    img.save(buf, format="JPEG", quality=80)
                    raw = buf.getvalue()
                self._last_jpeg = raw
                return raw
        except Exception as e:
            print(f"  [LINUX CAPTURE WARN] {e}", flush=True)
        return self._last_jpeg

    def _scale(self, x: int, y: int) -> tuple[int, int]:
        return int(x * self.screen_w / self.width), int(y * self.screen_h / self.height)

    async def execute_command(self, cmd: dict[str, Any]) -> tuple[str, Optional[str]]:
        ctype = cmd.get("type", "")
        if self.dry_run:
            print(f"  [LINUX DRY-RUN] {json.dumps(cmd)}", flush=True)
            return "succeeded", None

        if ctype == "computer.move":
            x = cmd.get("x", {}).get("absolute")
            y = cmd.get("y", {}).get("absolute")
            if x is not None and y is not None:
                sx, sy = self._scale(int(x), int(y))
                if self.wayland and shutil.which("ydotool"):
                    subprocess.run(["ydotool", "mousemove", "--absolute", "-x", str(sx), "-y", str(sy)], check=False)
                elif shutil.which("xdotool"):
                    subprocess.run(["xdotool", "mousemove", str(sx), str(sy)], check=False)
        elif ctype == "computer.click":
            btn = cmd.get("button", "left")
            if self.wayland and shutil.which("ydotool"):
                code = {"left": "0xC0", "right": "0xC1", "middle": "0xC2"}.get(btn, "0xC0")
                subprocess.run(["ydotool", "click", code], check=False)
            elif shutil.which("xdotool"):
                code = {"left": "1", "middle": "2", "right": "3"}.get(btn, "1")
                subprocess.run(["xdotool", "click", code], check=False)
        elif ctype == "computer.press":
            ch = cmd.get("character")
            if ch and shutil.which("xdotool"):
                subprocess.run(["xdotool", "type", "--clearmodifiers", "--", ch], check=False)
        elif ctype == "computer.sleep":
            dur = float(cmd.get("duration") or cmd.get("seconds") or (cmd.get("ms", 100) / 1000.0))
            await asyncio.sleep(min(dur, 2.0))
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


def build_html(width: int, height: int, use_mic: bool) -> str:
    return f"""<!doctype html>
<html>
<head>
<meta charset="utf-8" />
<title>Skydive Linux PoC</title>
<style>
  body {{ background:#111; color:#eee; font-family:monospace; margin:16px; }}
  canvas {{ border:1px solid #444; max-width:100%; height:auto; display:block; }}
  #controls {{ margin:12px 0; display:flex; gap:8px; }}
  input {{ flex:1; padding:8px; background:#222; color:#fff; border:1px solid #555; }}
  button {{ padding:8px 14px; background:#2a8; color:#fff; border:none; cursor:pointer; }}
  pre {{ background:#1a1a1a; padding:10px; max-height:240px; overflow:auto; font-size:12px; }}
</style>
</head>
<body>
<h3>Skydive Linux WebRTC PoC ({width}x{height})</h3>
<canvas id="screen" width="{width}" height="{height}"></canvas>
<audio id="remoteAudio" autoplay></audio>
<div id="controls">
  <input id="promptInput" placeholder="Send live mid-session text steering (input.text.append)..." />
  <button id="sendBtn">Send</button>
</div>
<pre id="log"></pre>
<script>
const W = {width}, H = {height}, USE_MIC = {"true" if use_mic else "false"};
const canvas = document.getElementById('screen');
const ctx = canvas.getContext('2d');
const logEl = document.getElementById('log');
let ws = null;
let dc = null;

function uiLog(line) {{
  logEl.textContent += line + '\\n';
  logEl.scrollTop = logEl.scrollHeight;
  console.log(line);
  if (ws && ws.readyState === WebSocket.OPEN) {{
    ws.send(JSON.stringify({{ kind: 'log', message: line }}));
  }}
}}

async function start() {{
  ws = new WebSocket(`ws://${{location.host}}/ws`);
  await new Promise((res, rej) => {{ ws.onopen = res; ws.onerror = rej; }});
  ws.binaryType = 'arraybuffer';

  let latestBitmap = null;
  ws.onmessage = async (ev) => {{
    if (ev.data instanceof ArrayBuffer) {{
      const blob = new Blob([ev.data], {{ type: 'image/jpeg' }});
      latestBitmap = await createImageBitmap(blob);
      ctx.drawImage(latestBitmap, 0, 0, W, H);
      return;
    }}
    const msg = JSON.parse(ev.data);
    if (msg.kind === 'dc_send' && dc && dc.readyState === 'open') {{
      dc.send(JSON.stringify(msg.event));
    }}
  }};

  let tick = 0;
  setInterval(() => {{
    if (latestBitmap) {{
      ctx.drawImage(latestBitmap, 0, 0, W, H);
    }}
    ctx.fillStyle = (tick++ % 2 === 0) ? '#010101' : '#020202';
    ctx.fillRect(0, H - 1, 1, 1);
  }}, 100);

  const videoTrack = canvas.captureStream(15).getVideoTracks()[0];

  let audioTrack;
  if (USE_MIC && navigator.mediaDevices && navigator.mediaDevices.getUserMedia) {{
    const mic = await navigator.mediaDevices.getUserMedia({{ audio: {{ sampleRate: 48000, channelCount: 2 }} }});
    audioTrack = mic.getAudioTracks()[0];
    uiLog('[AUDIO] Using live microphone');
  }} else {{
    const ac = new AudioContext({{ sampleRate: 48000 }});
    const dest = ac.createMediaStreamDestination();
    const osc = ac.createOscillator();
    const gain = ac.createGain();
    gain.gain.value = 0.00001;
    osc.connect(gain);
    gain.connect(dest);
    osc.start();
    audioTrack = dest.stream.getAudioTracks()[0];
  }}

  const pc = new RTCPeerConnection();
  pc.addTransceiver(audioTrack, {{ direction: 'sendrecv' }});
  const videoTx = pc.addTransceiver(videoTrack, {{ direction: 'sendonly' }});
  const vCaps = RTCRtpSender.getCapabilities('video').codecs;
  const h264 = vCaps.filter(c => c.mimeType.toLowerCase() === 'video/h264' || c.mimeType.toLowerCase() === 'video/rtx');
  if (h264.length) videoTx.setCodecPreferences(h264);

  dc = pc.createDataChannel('', {{ negotiated: true, id: 0, ordered: true }});
  dc.onopen = () => {{
    uiLog('[DC] OPEN');
    ws.send(JSON.stringify({{ kind: 'dc_open' }}));
  }};
  dc.onclose = () => {{
    uiLog('[DC] CLOSED');
    ws.send(JSON.stringify({{ kind: 'dc_closed' }}));
  }};
  dc.onmessage = (e) => {{
    ws.send(JSON.stringify({{ kind: 'dc_recv', raw: e.data }}));
    try {{
      const ev = JSON.parse(e.data);
      uiLog('[SKYDIVE] ' + ev.type + ': ' + e.data.slice(0, 300));
    }} catch {{
      uiLog('[SKYDIVE] ' + String(e.data).slice(0, 300));
    }}
  }};

  pc.ontrack = (e) => {{
    uiLog('[PC] Remote track: ' + e.track.kind);
    if (e.track.kind === 'audio') {{
      const el = document.getElementById('remoteAudio');
      el.srcObject = new MediaStream([e.track]);
      el.play().catch(() => {{}});
    }}
  }};
  pc.onconnectionstatechange = () => uiLog('[PC] state=' + pc.connectionState);

  const offer = await pc.createOffer();
  await pc.setLocalDescription(offer);
  await new Promise(resolve => {{
    if (pc.iceGatheringState === 'complete') return resolve();
    pc.onicegatheringstatechange = () => {{ if (pc.iceGatheringState === 'complete') resolve(); }};
    setTimeout(resolve, 4000);
  }});

  const resp = await fetch('/offer', {{
    method: 'POST',
    headers: {{ 'Content-Type': 'application/json' }},
    body: JSON.stringify({{ sdp: pc.localDescription.sdp }})
  }});
  const text = await resp.text();
  if (!resp.ok) {{
    uiLog('[OFFER ERR] ' + resp.status + ' ' + text);
    return;
  }}
  const ans = JSON.parse(text);
  uiLog('[SESSION] id=' + (ans.session && ans.session.id));
  await pc.setRemoteDescription({{ type: 'answer', sdp: ans.transport.sdp }});
}}

function sendPrompt() {{
  const input = document.getElementById('promptInput');
  const text = input.value.trim();
  if (!text || !dc || dc.readyState !== 'open') return;
  input.value = '';
  const evt = {{
    event_id: 'evt_' + crypto.randomUUID(),
    type: 'input.text.append',
    text,
    source: 'typed',
    submission_id: crypto.randomUUID(),
  }};
  dc.send(JSON.stringify(evt));
  uiLog('[USER SEND] ' + text);
}}
document.getElementById('sendBtn').onclick = sendPrompt;
document.getElementById('promptInput').addEventListener('keydown', (e) => {{
  if (e.key === 'Enter') sendPrompt();
}});

start().catch(err => uiLog('[FATAL] ' + (err.stack || err)));
</script>
</body>
</html>"""


# ---------------------------------------------------------------------------
# Main Server & Event Loop
# ---------------------------------------------------------------------------


async def run_poc(args: argparse.Namespace) -> None:
    access_token, account_id = load_codex_auth()

    if args.mode == "sandbox":
        backend: BaseBackend = SandboxBackend()
    elif args.mode == "linux":
        backend = LinuxDesktopBackend(dry_run=not args.live_input)
    elif args.mode == "android":
        backend = AndroidAdbBackend(dry_run=not args.live_input)
    else:
        raise ValueError(f"Unknown mode: {args.mode}")

    t_start = time.monotonic()
    finished = asyncio.Event()
    steering_sent = False

    async def handle_index(_request: web.Request) -> web.Response:
        return web.Response(text=build_html(backend.width, backend.height, use_mic=args.ui), content_type="text/html")

    async def handle_offer(request: web.Request) -> web.Response:
        body = await request.json()
        context = (
            f"You are controlling a {backend.platform_hint}. "
            f"Click coordinates are in image pixels (0..{backend.width}, 0..{backend.height}). "
            "There is no macOS menu bar. After completing all requested steps, issue computer.stop."
        )
        session_obj: dict[str, Any] = {
            "type": "skydive",
            "computer": {
                "platform": "macos",
                "reasoning_effort": args.reasoning_effort,
                "timing": {
                    "sleep_mode": "relative",
                    "client_monotonic": True,
                    "client_action_freshness": True,
                },
            },
            "context": context,
        }
        if args.prompt:
            session_obj["input"] = [
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": args.prompt}],
                }
            ]

        payload = {
            "session": session_obj,
            "transport": {
                "type": "webrtc",
                "dcid": 0,
                "sdp": body["sdp"],
            },
        }
        req = urllib.request.Request(
            "https://chatgpt.com/realtime/sd",
            data=json.dumps(payload).encode("utf-8"),
            method="POST",
            headers={
                "Authorization": f"Bearer {access_token}",
                "ChatGPT-Account-ID": account_id,
                "Content-Type": "application/json",
                "User-Agent": "Skydive/1.0 (macOS) SkydiveEvents/1",
                "OAI-Client-Version": "26.1213.1002518",
            },
        )
        try:
            with urllib.request.urlopen(req, timeout=20) as resp:
                return web.Response(
                    status=resp.status, text=resp.read().decode("utf-8"), content_type="application/json"
                )
        except urllib.error.HTTPError as e:
            return web.Response(status=e.code, text=e.read().decode("utf-8"), content_type="application/json")

    async def handle_ws(request: web.Request) -> web.WebSocketResponse:
        nonlocal steering_sent
        ws = web.WebSocketResponse()
        await ws.prepare(request)

        async def push_frames() -> None:
            try:
                while not ws.closed:
                    jpg = await asyncio.to_thread(backend.render_jpeg)
                    await ws.send_bytes(jpg)
                    await asyncio.sleep(1.0 / args.fps)
            except asyncio.CancelledError:
                pass
            except Exception as e:
                print(f"[FRAME LOOP ERR] {e}", flush=True)

        frame_task = asyncio.create_task(push_frames())

        try:
            async for ws_msg in ws:
                if ws_msg.type != web.WSMsgType.TEXT:
                    continue
                pkt = json.loads(ws_msg.data)
                kind = pkt.get("kind")
                if kind == "log":
                    print(pkt["message"], flush=True)
                elif kind == "dc_closed":
                    if not args.ui:
                        finished.set()
                elif kind == "dc_recv":
                    raw = pkt["raw"]
                    ev = json.loads(raw)
                    etype = ev.get("type")
                    dt = time.monotonic() - t_start
                    print(f"[{dt:5.2f}s] [SKYDIVE -> CLIENT] {etype}: {raw[:500]}", flush=True)

                    if etype == "computer.commands":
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
                            status, out_text = await backend.execute_command(cmd)
                            res_item: dict[str, Any] = {
                                "command_id": cid,
                                "status": status,
                                "timestamp": int((time.monotonic() - t_start) * 1_000_000),
                            }
                            if out_text is not None:
                                res_item["output"] = out_text
                            results.append(res_item)

                        jpg = await asyncio.to_thread(backend.render_jpeg)
                        await ws.send_bytes(jpg)

                        if results:
                            ack = {
                                "event_id": f"evt_{uuid.uuid4().hex}",
                                "type": "computer.command.results",
                                "results": results,
                                "held_modifiers": [],
                            }
                            print(
                                f"[{time.monotonic() - t_start:5.2f}s] [CLIENT -> SKYDIVE] "
                                f"computer.command.results ({len(results)} cmds)",
                                flush=True,
                            )
                            await ws.send_json({"kind": "dc_send", "event": ack})

                        if (
                            args.steer_on_step2
                            and isinstance(backend, SandboxBackend)
                            and backend.step == 2
                            and not steering_sent
                        ):
                            steering_sent = True
                            steer_evt = {
                                "event_id": f"evt_{uuid.uuid4().hex}",
                                "type": "input.text.append",
                                "text": args.steer_on_step2,
                                "source": "typed",
                                "submission_id": str(uuid.uuid4()),
                            }
                            print(
                                f"[{time.monotonic() - t_start:5.2f}s] [CLIENT -> SKYDIVE] "
                                f"input.text.append: {args.steer_on_step2!r}",
                                flush=True,
                            )
                            await ws.send_json({"kind": "dc_send", "event": steer_evt})

                        if saw_stop and not args.ui:
                            print("[DONE] Model issued computer.stop!", flush=True)
                            await asyncio.sleep(1.0)
                            finished.set()
        finally:
            frame_task.cancel()
        return ws

    app = web.Application()
    app.router.add_get("/", handle_index)
    app.router.add_post("/offer", handle_offer)
    app.router.add_get("/ws", handle_ws)

    runner = web.AppRunner(app)
    await runner.setup()
    site = web.TCPSite(runner, "127.0.0.1", args.port)
    await site.start()
    port = site._server.sockets[0].getsockname()[1]
    url = f"http://127.0.0.1:{port}/"
    print(f"[SERVER] Skydive Linux PoC listening on {url} (mode={args.mode})", flush=True)

    proc = None
    if args.ui:
        print(f"[UI] Open {url} in Chrome to use live voice + text + video!", flush=True)
        await finished.wait()
    else:
        chrome = shutil.which("google-chrome") or shutil.which("google-chrome-stable") or shutil.which("chromium")
        if not chrome:
            raise RuntimeError("No Chrome/Chromium binary found in PATH")
        proc = subprocess.Popen(
            [
                chrome,
                "--headless=new",
                "--no-sandbox",
                "--disable-gpu-sandbox",
                "--autoplay-policy=no-user-gesture-required",
                "--use-fake-ui-for-media-stream",
                url,
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            await asyncio.wait_for(finished.wait(), timeout=args.timeout)
        except asyncio.TimeoutError:
            print(f"[TIMEOUT] Reached {args.timeout}s", flush=True)
        finally:
            if proc:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except Exception:
                    proc.kill()

    await runner.cleanup()


def main() -> None:
    p = argparse.ArgumentParser(description="Skydive Linux/Android WebRTC PoC")
    p.add_argument("--mode", choices=["sandbox", "linux", "android"], default="sandbox")
    p.add_argument(
        "--prompt",
        default="Complete the on-screen task steps in order, then stop when it says ALL STEPS COMPLETE.",
    )
    p.add_argument(
        "--steer-on-step2",
        default="",
        help="Optional mid-session input.text.append message to test when sandbox hits step 2",
    )
    p.add_argument("--reasoning-effort", default="low", choices=["none", "xlow", "low", "medium", "high"])
    p.add_argument("--fps", type=float, default=10.0)
    p.add_argument("--timeout", type=float, default=35.0)
    p.add_argument("--port", type=int, default=0)
    p.add_argument(
        "--ui", action="store_true", help="Keep server open so you can open it in Chrome with real mic/audio"
    )
    p.add_argument(
        "--live-input",
        action="store_true",
        help="Actually inject mouse/keyboard events in linux/android modes (default is dry-run)",
    )
    args = p.parse_args()
    asyncio.run(run_poc(args))


if __name__ == "__main__":
    main()
