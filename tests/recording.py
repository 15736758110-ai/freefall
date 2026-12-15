"""Record the isolated compositor on a wall clock, including idle time."""

import json
import subprocess
import threading
import time
from contextlib import contextmanager


def encode_video(output):
    frames = [json.loads(line) for line in (output / "frames.jsonl").read_text().splitlines()]
    if len(frames) < 2 or not frames[-1].get("end"):
        raise RuntimeError("Incomplete screen recording")
    timeline = output / "screen.ffconcat"
    with timeline.open("w") as manifest:
        print("ffconcat version 1.0", file=manifest)
        for frame, following in zip(frames, frames[1:]):
            print(f"file frames/{frame['file']}", file=manifest)
            print(f"duration {following['time'] - frame['time']:.6f}", file=manifest)
        print(f"file frames/{frames[-2]['file']}", file=manifest)
    audio = []
    timing = output / "audio-start.json"
    if timing.exists() and (output / "instruction.wav").exists():
        offset = json.loads(timing.read_text())["instruction"] - frames[0]["time"]
        audio = ["-itsoffset", str(offset), "-i", output / "instruction.wav", "-c:a", "aac", "-af", "apad", "-shortest"]
    subprocess.run(
        [
            "ffmpeg",
            "-v",
            "error",
            "-nostdin",
            "-i",
            timeline,
            *audio,
            "-vf",
            "fps=20",
            "-c:v",
            "libx264",
            "-threads",
            "4",
            "-pix_fmt",
            "yuv420p",
            "-crf",
            "15",
            "-movflags",
            "+faststart",
            output / "screen.mp4",
        ],
        check=True,
        timeout=120,
    )


@contextmanager
def record_screen(output):
    frames = output / "frames"
    frames.mkdir()
    done = threading.Event()
    errors = []

    def record():
        previous = None
        count = 0
        try:
            with (output / "frames.jsonl").open("w") as manifest:
                while not done.is_set():
                    start = time.monotonic()
                    raw = subprocess.check_output(["grim", "-c", "-l", "2", "-"], timeout=3)
                    timestamp = time.time()
                    if raw != previous:
                        name = f"{count:05}.png"
                        (frames / name).write_bytes(raw)
                        print(json.dumps({"time": timestamp, "file": name}), file=manifest, flush=True)
                        previous = raw
                        count += 1
                    done.wait(max(0, start + 0.05 - time.monotonic()))
                print(json.dumps({"time": time.time(), "end": True}), file=manifest)
        except Exception as exc:
            errors.append(exc)

    worker = threading.Thread(target=record)
    worker.start()
    try:
        yield
    finally:
        done.set()
        worker.join()
    if errors:
        raise errors[0]
    encode_video(output)
