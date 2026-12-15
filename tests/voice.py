"""An isolated PulseAudio server with separate virtual microphone and speaker sinks."""

import array
import io
import json
import os
import subprocess
import tempfile
import time
import wave
from contextlib import ExitStack, contextmanager
from pathlib import Path
from unittest.mock import patch


def pulse(*args):
    return subprocess.check_output(["pactl", *args], stderr=subprocess.DEVNULL, timeout=3).decode()


def wait_for(predicate, timeout=5):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            if predicate():
                return
        except subprocess.CalledProcessError:
            pass
        time.sleep(0.05)
    raise RuntimeError("Virtual audio device did not become ready")


def inject(instruction, *, monitors=1):
    wait_for(lambda: len(pulse("list", "short", "source-outputs").splitlines()) > monitors, timeout=12)
    wav = subprocess.check_output(
        ["espeak-ng", "-v", "en-us", "-s", "155", "--stdout", "--stdin"], input=instruction.encode(), timeout=5
    )
    # Start the recording before playback. The monitor source is silent until the sink is active.
    with wave.open(io.BytesIO(wav)) as source, tempfile.TemporaryFile() as audio:
        audio.write(bytes(source.getframerate()))
        audio.write(source.readframes(source.getnframes()))
        audio.seek(0)
        return subprocess.Popen(
            [
                "pacat",
                "--playback",
                "--device=instruction",
                f"--rate={source.getframerate()}",
                "--raw",
                "--channels=1",
                "--format=s16le",
                "--latency-msec=70",
            ],
            stdin=audio,
        )


def stop(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


@contextmanager
def virtual_audio(output, *, record_mic=False):
    with tempfile.TemporaryDirectory(prefix="sound-") as root:
        socket = Path(root) / "pulse"
        env = dict(
            PULSE_RUNTIME_PATH=root,
            PULSE_STATE_PATH=root,
            PULSE_SERVER=f"unix:{socket}",
            PULSE_SOURCE="instruction.monitor",
            PULSE_SINK="readback",
            PULSE_COOKIE=f"{root}/cookie",
        )
        with patch.dict(os.environ, env), (output / "pulse.log").open("wb") as log:
            server = subprocess.Popen(
                [
                    "pulseaudio",
                    "--daemonize=no",
                    "--exit-idle-time=-1",
                    "--use-pid-file=no",
                    "-n",
                    f"--load=module-native-protocol-unix socket={socket}",
                    "--load=module-null-sink sink_name=instruction rate=48000",
                    "--load=module-null-sink sink_name=readback rate=48000",
                ],
                stdout=log,
                stderr=log,
            )
            try:
                wait_for(lambda: socket.is_socket() and pulse("info"))
                sources = {line.split()[1] for line in pulse("list", "short", "sources").splitlines()}
                if sources != {"instruction.monitor", "readback.monitor"}:
                    raise RuntimeError("Refusing to record outside the isolated audio server")
                devices = ["readback", "instruction"] if record_mic else ["readback"]
                clips = {}
                with ExitStack() as stack:
                    for device in devices:
                        raw = stack.enter_context(tempfile.TemporaryFile())
                        recorder = subprocess.Popen(
                            [
                                "pacat",
                                "--record",
                                f"--device={device}.monitor",
                                "--rate=48000",
                                "--channels=1",
                                "--format=s16le",
                                "--raw",
                                "--latency-msec=50",
                            ],
                            stdout=raw,
                        )
                        stack.callback(stop, recorder)
                        clips[device] = (recorder, raw)
                    wait_for(lambda: len(pulse("list", "short", "source-outputs").splitlines()) == len(devices))
                    # Null sinks can register before the first audio block reaches a monitor.
                    wait_for(lambda: all(os.fstat(raw.fileno()).st_size >= 9600 for _, raw in clips.values()))
                    yield
                    timing = {}
                    for device, (recorder, raw) in clips.items():
                        end = time.time()
                        stop(recorder)
                        raw.seek(0)
                        samples = array.array("h", raw.read())
                        timing[device] = end - len(samples) / 48000
                        with wave.open(str(output / f"{device}.wav"), "wb") as wav:
                            wav.setparams((1, 2, 48000, 0, "NONE", "not compressed"))
                            wav.writeframes(samples.tobytes())
                        audible = sum(abs(s) > 300 for s in samples)
                        if record_mic and device == "readback":
                            if audible:
                                raise RuntimeError("Unexpected playback in overlay-only test")
                        elif audible < 1000:
                            raise RuntimeError(f"Missing {device} audio ({audible} active samples)")
                        print(f"Isolated {device} verified ({audible} active samples)", flush=True)
                    (output / "audio-start.json").write_text(json.dumps(timing))
            finally:
                stop(server)


def test_speaker():
    with tempfile.TemporaryDirectory(prefix="freefall-playback-") as tmp:
        output = Path(tmp)
        with virtual_audio(output):
            subprocess.run(
                [
                    "cargo",
                    "test",
                    "--manifest-path",
                    "native/Cargo.toml",
                    "--locked",
                    "--bin",
                    "freefall-rtc",
                    "opus_over_local_webrtc_reaches_the_wav_sink",
                    "--",
                    "--nocapture",
                ],
                env={**os.environ, "FREEFALL_TEST_SPEAKER": os.environ["PULSE_SERVER"]},
                check=True,
                timeout=120,
            )
            time.sleep(0.25)
        with wave.open(str(output / "readback.wav")) as wav:
            samples = array.array("h", wav.readframes(wav.getnframes()))
        active = [i for i, s in enumerate(samples) if abs(s) > 1000]
        if not active or active[-1] - active[0] < 9600:
            raise RuntimeError("Less than 200 ms of audible output")
        tone = samples[active[0] : active[-1]]
        crossings = sum(a < 0 <= b for a, b in zip(tone, tone[1:]))
        frequency = crossings * 48000 / len(tone)
        if not 410 < frequency < 470:
            raise RuntimeError(f"Expected a 440 Hz tone, heard {frequency:.1f} Hz")
        print(f"Received Opus through WebRTC and measured {frequency:.1f} Hz at the virtual speaker")


if __name__ == "__main__":
    test_speaker()
