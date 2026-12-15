"""Input to a compositor with virtual pointer and keyboard support."""

import json
import select
import subprocess

BUTTONS = {"left": 272, "middle": 274, "right": 273}
MODIFIERS = {
    "shift": 1,
    "ctrl": 4,
    "control": 4,
    "cmd": 4,
    "command": 4,
    "alt": 8,
    "option": 8,
    "super": 64,
    "meta": 64,
}
SHIFTED = dict(zip('~!@#$%^&*()_+{}|:"<>?', "\x601234567890-=[]\\;',./", strict=True))


def modifier_mask(keys: list[str]) -> int:
    mask = 0
    for key in keys:
        mask |= MODIFIERS[key.lower()]
    return mask


class VirtualInput:
    def __init__(self):
        self.proc = subprocess.Popen(["freefall-wayland"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        try:
            self._expect("ready")
        except OSError:
            self.close()
            raise

    def _expect(self, word: str) -> None:
        reader = self.proc.stdout
        if not reader or not select.select([reader], [], [], 2)[0] or reader.readline().strip() != word:
            raise OSError("Wayland input worker did not respond")

    def send(self, op, **args) -> None:
        assert self.proc.stdin
        self.proc.stdin.write(json.dumps({"op": op, **args}) + "\n")
        self.proc.stdin.flush()
        self._expect("ok")

    def close(self) -> None:
        if self.proc.stdin:
            try:
                self.proc.stdin.close()
            except BrokenPipeError:
                pass
        try:
            self.proc.wait(timeout=1)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        if self.proc.stdout:
            self.proc.stdout.close()
