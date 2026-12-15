"""An isolated PulseAudio server with separate virtual microphone and speaker sinks."""

import array
import io
import os
import subprocess
import tempfile
import time
import wave
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import patch


def pulse(*args):
    return subprocess.check_output(["pactl", *args], stderr=subprocess.DEVNULL, timeout=3).decode()


def wait_for(predicate):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        try:
            if predicate():
                return
        except subprocess.CalledProcessError:
            pass
        time.sleep(0.05)
    raise RuntimeError("Virtual audio device did not become ready")


def inject(instruction):
    wait_for(lambda: len(pulse("list", "short", "source-outputs").splitlines()) >= 2)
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
def virtual_audio(output):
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
                with tempfile.TemporaryFile() as raw:
                    recorder = subprocess.Popen(
                        [
                            "pacat",
                            "--record",
                            "--device=readback.monitor",
                            "--rate=48000",
                            "--channels=1",
                            "--format=s16le",
                            "--raw",
                            "--latency-msec=50",
                        ],
                        stdout=raw,
                    )
                    try:
                        wait_for(lambda: pulse("list", "short", "source-outputs"))
                        yield
                    finally:
                        stop(recorder)
                    raw.seek(0)
                    samples = array.array("h", raw.read())
                    with wave.open(str(output / "readback.wav"), "wb") as wav:
                        wav.setparams((1, 2, 48000, 0, "NONE", "not compressed"))
                        wav.writeframes(samples.tobytes())
                    audible = sum(abs(s) > 300 for s in samples)
                    if audible < 1000:
                        raise RuntimeError(f"Missing local speech ({audible} active samples)")
                    print(f"Local speech on isolated output verified ({audible} active samples)", flush=True)
            finally:
                stop(server)
