"""Run the actual freefall page in a disposable Chrome profile. Offline unless --live is given."""

import argparse
import asyncio
import json
import os
import shutil
import subprocess
import tempfile
import wave
from pathlib import Path
from unittest.mock import patch

from aiohttp import ClientSession

from freefall import cli

DRIVER = """
const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
async function until(ready, label) {
  for (let attempt = 0; attempt < 250; attempt++) {
    if (ready()) return;
    await wait(40);
  }
  throw new Error('Timed out waiting for ' + label);
}
const check = (ok, msg) => { if (!ok) throw new Error(msg); };
async function disconnect(s) {
  el('disconnectBtn').click();
  check(!current && !el('connectBtn').disabled && el('disconnectBtn').disabled, 'UI still connected');
  check(s.abort.signal.aborted && (!s.pc || s.pc.signalingState === 'closed'), 'Peer still running');
  check(s.tracks.every(t => t.readyState === 'ended'), 'Media still active');
  await until(() => s.ws.readyState === WebSocket.CLOSED, 'socket close');
  await wait(150);
}
async function offline() {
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
  for (let i = 0; i < 2; i++) {
    el('connectBtn').click();
    const s = current;
    await until(() => s.pc?.localDescription, 'text fallback');
    await until(() => s.pc.iceGatheringState === 'complete', 'ICE');
    await wait(150);
    await overlay('test');
    await until(() => ctx.getImageData(canvas.width/2,canvas.height/2-70,1,1).data[1]>155, 'cyan box');
    await overlay('clear');
    await until(() => ctx.getImageData(canvas.width/2,canvas.height/2-70,1,1).data[1]<120, 'clear');
    await disconnect(s);
  }
  el('connectBtn').click();
  const last = current;
  await until(() => last.pc?.localDescription, 'final offer');
  await until(() => !current, 'automatic disconnect');
  check(last.tracks.every(t => t.readyState === 'ended'), 'Session limit left a track running');
  check(last.pc.signalingState === 'closed', 'Session limit left the peer connected');
  check(el('statusPill').textContent.includes('time limit'), 'Missing timeout status');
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
    await wait(300);
    const pixels=ctx.getImageData(0,0,canvas.width,canvas.height).data;
    let cyan=0;
    for(let i=0;i<pixels.length;i+=4) if(pixels[i]<100 && pixels[i+1]>150 && pixels[i+2]>150) cyan++;
    check(cyan>150, 'No visible ink in canvas');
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
  await until(() => el('reply').textContent.toUpperCase().includes('OCEAN'), 'spoken instruction');
  await stats(s);
  uiLog('[VOICE] ' + el('audioStats').textContent);
  el('clearAudioBtn').click();
  await wait(500);
  await disconnect(s);
}
(TEST_MODE)().then(() => uiLog('[TEST] PASS')).catch(e => uiLog('[TEST] FAIL ' + e.stack));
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
        dest.writeframes(bytes(4 * params.framerate) + samples + bytes(4 * params.framerate))
    return [
        "--use-fake-device-for-media-stream",
        "--use-fake-ui-for-media-stream",
        f"--use-file-for-fake-audio-capture={path}%noloop",
    ]


async def run(live, voice):
    chrome = shutil.which("google-chrome") or shutil.which("chromium")
    if not chrome:
        raise RuntimeError("Chrome or Chromium is required")
    with tempfile.TemporaryDirectory(prefix="freefall-ui-", ignore_cleanup_errors=True) as tmp:
        trace = Path(tmp) / "browser.jsonl"
        html = cli.build_html
        ready = asyncio.Event()
        start = cli.web.TCPSite.start
        url = ""

        async def listening(site):
            nonlocal url
            await start(site)
            url = f"http://127.0.0.1:{site._server.sockets[0].getsockname()[1]}/"
            ready.set()

        def page(*args, **kwargs):
            driver = DRIVER.replace("TEST_MODE", "voice" if voice else "live" if live else "offline")
            return html(*args, **kwargs).replace("</body>", f"<script>{driver}</script></body>")

        offers = 0

        async def offline_offer(_session, _sdp):
            nonlocal offers
            offers += 1
            await asyncio.sleep(10)
            raise AssertionError("Offer was not canceled")

        args = cli.parse_args(["--ui", "--trace", str(trace), *([] if live else ["--timeout", "2"])])
        with (
            patch.object(cli.web.TCPSite, "start", listening),
            patch.object(cli, "build_html", page),
            patch.object(cli, "signal_offer", cli.signal_offer if live else offline_offer),
        ):
            task = asyncio.create_task(cli.run_poc(args))
            try:
                await asyncio.wait_for(ready.wait(), 4)
                async with ClientSession() as client:
                    async with client.post(url + "offer", headers={"Origin": "https://example.invalid"}) as resp:
                        if resp.status != 403:
                            raise RuntimeError("Unexpected cross-origin access")
                proc = await asyncio.create_subprocess_exec(
                    chrome,
                    "--headless=new",
                    *(synthetic_mic(tmp) if voice else []),
                    f"--user-data-dir={tmp}/chrome",
                    "--no-first-run",
                    "--password-store=basic",
                    "--mute-audio",
                    "--disable-background-networking",
                    "--autoplay-policy=no-user-gesture-required",
                    url,
                    env={**os.environ, "PULSE_SERVER": f"unix:{tmp}/disabled"},
                    stdout=asyncio.subprocess.DEVNULL,
                    stderr=asyncio.subprocess.DEVNULL,
                )
                try:
                    for _ in range(500):
                        text = trace.read_text()
                        if "[TEST] " in text or proc.returncode is not None:
                            break
                        await asyncio.sleep(0.1)
                    if "[TEST] PASS" not in text or "[JS ERR]" in text or "[JS REJECT]" in text:
                        raise RuntimeError("Browser lifecycle test failed")
                    events = [json.loads(line) for line in text.splitlines()]
                    expected = 1 if voice else 2 if live else 4
                    if sum(e["dir"] == "end" for e in events) != expected:
                        raise RuntimeError(f"Missing disconnect event in {[e['dir'] for e in events]}")
                    if voice:
                        if any(e["event"].get("type") == "input.text.append" for e in events):
                            raise RuntimeError("Unexpected text steering in voice test")
                        if any(e["event"].get("type") == "error" for e in events):
                            raise RuntimeError("Voice protocol error")
                    elif live:
                        if sum(e["event"].get("type") == "input.accepted" for e in events) != 2:
                            raise RuntimeError("Text steering not acknowledged")
                    elif offers != 3:
                        raise RuntimeError(f"Unexpected signaling attempts: {offers}")
                finally:
                    if proc.returncode is None:
                        proc.terminate()
                    await asyncio.wait_for(proc.wait(), 5)
                    await asyncio.sleep(0.25)
            finally:
                task.cancel()
                await asyncio.gather(task, return_exceptions=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true")
    parser.add_argument("--voice", action="store_true")
    options = parser.parse_args()
    if options.voice and not options.live:
        parser.error("--voice requires --live")
    asyncio.run(run(options.live, options.voice))
