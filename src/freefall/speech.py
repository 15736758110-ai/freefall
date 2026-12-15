"""Optional local readback of ink labels. Never read text being entered into apps."""

import asyncio
import io
import wave
from time import monotonic


async def _pipe(args: list[str], data: bytes) -> bytes:
    proc = await asyncio.create_subprocess_exec(*args, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE)
    try:
        output, _ = await proc.communicate(data)
        if proc.returncode:
            raise OSError(f"{args[0]} exited with status {proc.returncode}")
        return output
    finally:
        if proc.returncode is None:
            proc.kill()
            await proc.wait()


async def speak(text: str) -> None:
    data = await _pipe(["espeak-ng", "--stdin", "--stdout"], text.encode())
    with wave.open(io.BytesIO(data)) as sound:
        await _pipe(
            [
                "pacat",
                "--playback",
                "--raw",
                "--format=s16le",
                "--channels=1",
                f"--rate={sound.getframerate()}",
                "--latency-msec=75",
                "--client-name=Freefall-readback",
            ],
            sound.readframes(sound.getnframes()),
        )


class Readback:
    def __init__(self):
        self.queue: asyncio.Queue[str] = asyncio.Queue(maxsize=5)
        self.last_label = ""
        self.last_seen = 0.0
        self.task = asyncio.create_task(self._run())

    def add(self, label: str) -> None:
        normalized = " ".join(label.split()).casefold()
        if not normalized:
            return
        now = monotonic()
        redraw = normalized == self.last_label and now - self.last_seen < 4
        self.last_label, self.last_seen = normalized, now
        if redraw:
            return
        if self.queue.full():
            self.queue.get_nowait()
        self.queue.put_nowait(label[:1000])

    async def _run(self) -> None:
        while True:
            text = await self.queue.get()
            try:
                print("[LOCAL SPEECH] Reading ink label", flush=True)
                await speak(text)
            except (OSError, wave.Error) as error:
                print(f"[LOCAL SPEECH] {error}", flush=True)

    async def stop(self) -> None:
        self.task.cancel()
        await asyncio.gather(self.task, return_exceptions=True)
