"""Run the actual freefall page in a disposable Chrome profile. Offline unless --live is given."""

import argparse
import asyncio
import json
import os
import re
import shutil
import subprocess
import tempfile
import uuid
import wave
from pathlib import Path

from aiohttp import ClientSession

ROOT = Path(__file__).resolve().parents[1]
RAPID_CONNECTIONS = 10

DRIVER = """
const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
async function until(ready, label, seconds = 10) {
  const end = performance.now() + seconds * 1000;
  while (performance.now() < end) {
    if (ready()) return;
    await wait(40);
  }
  const detail = ['statusPill', 'audioStats', 'reply'].map(id => el(id).textContent).join(' | ');
  throw new Error('Timed out waiting for ' + label + ' (' + detail + ')');
}
const check = (ok, msg) => { if (!ok) throw new Error(msg); };
const greenAt = (x, y) => ctx.getImageData(x, y, 1, 1).data[1];
async function checkOverlay() {
  const edge = () => greenAt(canvas.width/2, canvas.height/2-70);
  await overlay('test');
  await until(() => edge() > 155, 'cyan box');
  await overlay('clear');
  await until(() => edge() < 120, 'clear');
}
async function visibleInk() {
  await until(() => {
    const pixels = ctx.getImageData(0, 0, canvas.width, canvas.height).data;
    let cyan = 0;
    for (let i = 0; i < pixels.length; i += 4) {
      if (pixels[i] < 100 && pixels[i+1] > 150 && pixels[i+2] > 150 && ++cyan > 150) return true;
    }
    return false;
  }, 'visible reply ink');
}
async function disconnect(s, waitForClose = true) {
  el('disconnectBtn').click();
  check(!current && !el('connectBtn').disabled && el('disconnectBtn').disabled, 'UI still connected');
  check(s.abort.signal.aborted && (!s.pc || s.pc.signalingState === 'closed'), 'Peer still running');
  check(s.tracks.every(t => t.readyState === 'ended'), 'Media still active');
  if (waitForClose) await until(() => s.ws.readyState === WebSocket.CLOSED, 'socket close');
}
async function offline() {
  await checkOverlay();
  check(!current && el('statusPill').textContent.includes('Disconnected'), 'Overlay started a connection');
  let offers = 0, canceled = 0;
  const originalFetch = window.fetch;
  window.fetch = (url, options) => {
    if (url !== '/offer') return originalFetch(url, options);
    offers++;
    return new Promise((_, reject) => options.signal.addEventListener('abort', () => {
      canceled++;
      reject(new DOMException('Canceled', 'AbortError'));
    }, {once:true}));
  };
  let release;
  const deferred = new Promise(resolve => { release = resolve; });
  const track = canvas.captureStream(1).getVideoTracks()[0];
  navigator.mediaDevices.getUserMedia = () => deferred;
  el('micEnabled').checked = true;
  el('connectBtn').click();
  const first = current;
  await until(() => first.ws.readyState === WebSocket.OPEN, 'first socket');
  await disconnect(first);
  release({getTracks:() => [track], getAudioTracks:() => [track]});
  await until(() => track.readyState === 'ended', 'late mic cleanup');
  navigator.mediaDevices.getUserMedia = () => Promise.reject(new Error('Test denial'));
  const capture = canvas.captureStream.bind(canvas);
  let startedWithFrame = false;
  canvas.captureStream = fps => {
    startedWithFrame = greenAt(310, 330) > 145;
    return capture(fps);
  };
  for (let i = 0; i < 2; i++) {
    el('connectBtn').click();
    const s = current;
    await until(() => s.pc?.localDescription, 'text fallback');
    check(startedWithFrame, 'Started streaming a placeholder');
    await until(() => s.pc.iceGatheringState === 'complete', 'ICE');
    await wait(150);
    await checkOverlay();
    await disconnect(s);
  }
  el('connectBtn').click();
  const last = current;
  await until(() => last.pc?.localDescription, 'final offer');
  await until(() => !current, 'automatic disconnect');
  check(last.tracks.every(t => t.readyState === 'ended'), 'Session limit left a track running');
  check(last.pc.signalingState === 'closed', 'Session limit left the peer connected');
  check(el('statusPill').textContent.includes('time limit'), 'Missing timeout status');
  check(offers === 3 && canceled === 3, 'Uncanceled offers ' + offers + '/' + canceled);
  for (let i = 0; i < RAPID_COUNT; ++i) {
    el('connectBtn').click();
    const s = current;
    await until(() => !current || s.pc?.localDescription, 'rapid reconnect');
    check(current === s, 'Rapid reconnect failed at ' + (i + 1) + ': ' + el('statusPill').textContent);
    await disconnect(s, i === RAPID_COUNT - 1);
  }
  check(offers === canceled, 'Rapid disconnect left an offer running');
}
async function live() {
  el('micEnabled').checked = false;
  for (const label of ['FIRST','SECOND']) {
    el('connectBtn').click();
    const s = current;
    await until(() => !el('sendBtn').disabled, 'session created');
    el('promptInput').value = 'Use text1 to put ' + label + ' in large cyan ink above the green button.';
    el('sendBtn').click();
    await until(() => el('reply').textContent.toUpperCase().includes(label), 'reply ' + label);
    await visibleInk();
    await disconnect(s);
  }
}
async function voice() {
  el('micEnabled').checked = true;
  el('connectBtn').click();
  const s = current;
  await until(() => !el('sendBtn').disabled, 'session created');
  check(s.mic?.enabled, 'No microphone track');
  el('muteMicBtn').click();
  check(!s.mic.enabled, 'Mute failed');
  el('muteMicBtn').click();
  check(s.mic.enabled, 'Unmute failed');
  await until(() => el('reply').textContent.toUpperCase().includes('OCEAN'), 'spoken instruction', 18);
  await visibleInk();
  await stats(s);
  uiLog('[VOICE] ' + el('audioStats').textContent);
  check(s.micEnergy > 0, 'No microphone signal measured');
  el('clearAudioBtn').click();
  await wait(500);
  await disconnect(s);
}
await (TEST_MODE)();
"""


def synthetic_mic(tmp):
    path = Path(tmp) / "spoken.wav"
    subprocess.run(
        [
            "espeak-ng",
            "-v",
            "en-us",
            "-s",
            "145",
            "-w",
            path,
            "Write the word Ocean in large cyan letters above the green button.",
        ],
        check=True,
    )
    with wave.open(str(path)) as source:
        params = source.getparams()
        samples = source.readframes(source.getnframes())
    with wave.open(str(path), "wb") as dest:
        dest.setparams(params)
        silence = bytes(4 * params.framerate * params.nchannels * params.sampwidth)
        dest.writeframes(silence + samples + silence)
    return [
        "--use-fake-device-for-media-stream",
        "--use-fake-ui-for-media-stream",
        f"--use-file-for-fake-audio-capture={path}%noloop",
    ]


async def wait_for_value(read, label):
    for _ in range(160):
        value = read()
        if value:
            return value
        await asyncio.sleep(0.05)
    raise RuntimeError(f"Timed out waiting for {label}")


async def check_origin(client, url):
    async with client.post(url + "offer", headers={"Origin": "https://example.invalid"}) as response:
        if response.status != 403:
            raise RuntimeError("Unexpected cross-origin access")
    async with client.get(url, headers={"Host": "example.invalid"}) as response:
        if response.status != 403:
            raise RuntimeError("Unexpected external host access")
    body = {"id": "00000000-0000-4000-b000-000000000000", "sdp": "offline"}
    async with client.post(url + "offer", headers={"Origin": url.rstrip("/")}, json=body) as response:
        if response.status != 409:
            raise RuntimeError("Offer allowed without an active connection")


async def check_handoff(client, url):
    def connect():
        return client.ws_connect(f"{url}ws?id={uuid.uuid4()}", origin=url.rstrip("/"))

    async with asyncio.timeout(5):
        async with connect() as first:
            await first.receive_bytes()
            # Simulate Chrome opening the next socket while the close frame is still in flight.
            pending = asyncio.ensure_future(connect())
            await asyncio.wait([pending], timeout=0.1)
            if pending.done():
                await pending.result().close()
                raise RuntimeError("Two simultaneous sessions were allowed")
        async with await pending as second:
            await second.receive_bytes()


async def exercise(client, tmp, url, driver):
    # Chrome chooses a private debugging port for this disposable profile only.
    active = Path(tmp) / "chrome" / "DevToolsActivePort"
    port = await wait_for_value(
        lambda: active.read_text().splitlines()[0] if active.is_file() and active.stat().st_size else None,
        "test browser",
    )
    async with client.get(f"http://127.0.0.1:{port}/json/list") as response:
        tab = next(t for t in await response.json() if t["type"] == "page" and t["url"] == "about:blank")
    async with client.ws_connect(tab["webSocketDebuggerUrl"]) as ws:
        await ws.send_json({"id": 1, "method": "Page.enable"})
        await ws.send_json({"id": 2, "method": "Page.navigate", "params": {"url": url}})
        async with asyncio.timeout(8):
            while (await ws.receive_json()).get("method") != "Page.loadEventFired":
                pass
        expression = "(async () => {\n" + driver + "\n})()"
        await ws.send_json(
            {"id": 3, "method": "Runtime.evaluate", "params": {"expression": expression, "awaitPromise": True}}
        )
        async with asyncio.timeout(55):
            while True:
                response = await ws.receive_json()
                if response.get("id") == 3:
                    break
        if "error" in response:
            raise RuntimeError(response["error"])
        if details := response["result"].get("exceptionDetails"):
            raise RuntimeError(details.get("exception", {}).get("description", details["text"]))


async def stop(proc):
    if proc.returncode is None:
        proc.terminate()
        try:
            await asyncio.wait_for(proc.wait(), 6)
        except TimeoutError:
            proc.kill()
            await proc.wait()
            raise


async def check_capture_failure(binary, tmp):
    trace = Path(tmp) / "no-display.jsonl"
    env = os.environ.copy()
    for key in ("DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "SWAYSOCK", "HYPRLAND_INSTANCE_SIGNATURE"):
        env.pop(key, None)
    env.update(HOME=tmp, CODEX_HOME=tmp, XDG_RUNTIME_DIR=tmp, PULSE_SERVER=f"unix:{tmp}/disabled")
    proc = await asyncio.create_subprocess_exec(
        binary,
        "--mode",
        "linux",
        "--no-overlay",
        "--transport",
        "chrome",
        "--timeout",
        "7",
        "--trace",
        trace,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    try:
        log, _ = await asyncio.wait_for(proc.communicate(), 16)
    finally:
        await stop(proc)
    if proc.returncode != 1 or b"freefall: Screen capture failed" not in log:
        raise RuntimeError(f"Missing display returned {proc.returncode}. {log[-500:]!r}")
    events = [json.loads(line)["dir"] for line in trace.read_text().splitlines()]
    if "end" not in events or "start" in events:
        raise RuntimeError(f"Expected a local capture failure before signaling, got {events}")
    print("Chrome reported missing display before signaling")


def check_trace(trace, live, voice):
    events = [json.loads(line) for line in trace.read_text().splitlines()]
    expected = 1 if voice else 2 if live else 6 + RAPID_CONNECTIONS
    if sum(e["dir"] == "end" for e in events) != expected:
        raise RuntimeError(f"Missing disconnect event in {[e['dir'] for e in events]}")
    if any(e["event"].get("type") == "error" or e["dir"] == "failure" for e in events):
        raise RuntimeError("Protocol or execution error")
    for entry in events:
        message = entry["event"].get("message", "")
        if message.startswith(("[JS ERR]", "[JS REJECT]", "[FATAL]")):
            raise RuntimeError(message)
        if message.startswith(("[VOICE]", "[SKYDIVE TEXT]")):
            print(message)
    if voice and any(e["event"].get("type") == "input.text.append" for e in events):
        raise RuntimeError("Unexpected text steering in voice test")
    if live:
        commands = [
            update["command"]["type"]
            for entry in events
            if entry["event"].get("type") == "computer.commands"
            for update in entry["event"]["updates"]
            if update["op"] == "ready"
        ]
        if any(kind in ("computer.click", "computer.text", "computer.press") for kind in commands):
            raise RuntimeError(f"Unrequested input during annotation task: {commands}")
    if live and not voice and sum(e["event"].get("type") == "input.accepted" for e in events) != 2:
        raise RuntimeError("Text steering not acknowledged")
    if not live and any(e["dir"] == "start" for e in events):
        raise RuntimeError("Offline test tried signaling")
    print(f"Verified {expected} browser connections and disconnects")


async def run(live, voice, binary):
    chrome = shutil.which("google-chrome") or shutil.which("google-chrome-stable") or shutil.which("chromium")
    if not chrome:
        raise RuntimeError("Chrome or Chromium is required")
    with tempfile.TemporaryDirectory(prefix="freefall-ui-", ignore_cleanup_errors=True) as tmp:
        if not live:
            await check_capture_failure(binary, tmp)
        trace = Path(tmp) / "browser.jsonl"
        log = Path(tmp) / "server.log"
        driver = DRIVER.replace("TEST_MODE", "voice" if voice else "live" if live else "offline")
        driver = driver.replace("RAPID_COUNT", str(RAPID_CONNECTIONS))
        with log.open("wb") as output:
            server = await asyncio.create_subprocess_exec(
                binary,
                "--ui",
                "--trace",
                trace,
                "--timeout",
                "30" if live else "2",
                env=os.environ if live else {**os.environ, "CODEX_HOME": tmp},
                stdout=output,
                stderr=output,
            )
        try:
            match = await wait_for_value(
                lambda: re.search(r"http://127\.0\.0\.1:\d+/", log.read_text()), "local server"
            )
            url = match.group()
            async with ClientSession() as client:
                await check_origin(client, url)
                if not live:
                    await check_handoff(client, url)
                proc = await asyncio.create_subprocess_exec(
                    chrome,
                    "--headless=new",
                    "--remote-debugging-port=0",
                    *(synthetic_mic(tmp) if voice else []),
                    f"--user-data-dir={tmp}/chrome",
                    "--no-first-run",
                    "--password-store=basic",
                    "--mute-audio",
                    "--disable-background-networking",
                    "--autoplay-policy=no-user-gesture-required",
                    "about:blank",
                    env={**os.environ, "PULSE_SERVER": f"unix:{tmp}/disabled", "CODEX_HOME": tmp},
                    stdout=asyncio.subprocess.DEVNULL,
                    stderr=asyncio.subprocess.DEVNULL,
                )
                try:
                    await exercise(client, tmp, url, driver)
                finally:
                    await stop(proc)
        finally:
            await stop(server)
        if server.returncode != 0:
            raise RuntimeError(f"Server exited with {server.returncode}")
        check_trace(trace, live, voice)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true")
    parser.add_argument("--voice", action="store_true")
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release/freefall")
    options = parser.parse_args()
    if options.voice and not options.live:
        parser.error("--voice requires --live")
    asyncio.run(run(options.live, options.voice, options.binary))
