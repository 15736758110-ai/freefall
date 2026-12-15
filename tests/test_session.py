import asyncio
import json
import threading
import unittest
from contextlib import asynccontextmanager
from unittest.mock import call, patch

from freefall import cli, speech


class TestReadback(unittest.IsolatedAsyncioTestCase):
    async def test_redrawing_a_label_does_not_repeat_the_audio(self):
        with patch.object(speech, "speak") as speak, patch.object(speech, "monotonic", side_effect=[0, 1, 3, 8, 9]):
            reader = speech.Readback()
            self.addAsyncCleanup(reader.stop)
            for label in ("Farewell", "  farewell ", "FAREWELL", "Farewell", "Done"):
                reader.add(label)
            await asyncio.sleep(0)
            self.assertEqual(speak.await_args_list, [call("Farewell"), call("Farewell"), call("Done")])


class LocalPeer:
    def __init__(self):
        self.frames = []
        self.messages = []
        self.first_frame = asyncio.Event()
        self.closed = False

    @asynccontextmanager
    async def open(self, *_args):
        try:
            yield self
        finally:
            self.closed = True

    async def offer(self):
        return "test"

    async def send_bytes(self, frame):
        self.frames.append(frame)
        self.first_frame.set()

    async def send_json(self, message):
        self.messages.append(message)

    async def __aiter__(self):
        await self.first_frame.wait()
        yield {"kind": "dc_recv", "raw": json.dumps({"type": "session.created"})}
        batch = {
            "type": "computer.commands",
            "updates": [
                {"op": "begin", "command_id": "a", "command": {"type": "computer.ink"}},
                {"op": "delta", "command_id": "a"},
                {"op": "ready", "command_id": "a", "command": {"type": "computer.ink", "tool": "text1", "points": []}},
            ],
        }
        yield {"kind": "dc_recv", "raw": json.dumps(batch)}
        yield {"kind": "dc_closed"}


class TestSession(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.peer = LocalPeer()
        self.enterContext(patch.dict("os.environ", {}, clear=True))
        self.enterContext(patch.object(cli, "native_peer", self.peer.open))
        self.enterContext(patch.object(cli, "signal_offer", return_value=(201, '{"transport":{"sdp":"offline"}}')))
        with patch("shutil.which", return_value="freefall-rtc"):
            self.args = cli.parse_args(["--transport", "rust", "--no-overlay", "--timeout", "2"])

    async def test_one_failure_report_for_completed_command_only(self):
        await cli.run_poc(self.args)
        replies = [m["event"] for m in self.peer.messages if m["kind"] == "dc_send"]
        self.assertEqual(len(replies), 1)
        self.assertEqual(replies[0]["type"], "computer.command.results")
        self.assertTrue(replies[0]["event_id"])
        (result,) = replies[0]["results"]
        self.assertIsInstance(result.pop("timestamp"), int)
        self.assertEqual(result, {"command_id": "a", "status": "failed", "code": "execution_failed"})
        self.assertTrue(self.peer.closed)

    async def test_capture_failure_never_sends_a_stale_frame(self):
        self.args.mode = "linux"
        with patch.object(cli.LinuxDesktopBackend, "render_jpeg", side_effect=OSError("No output")) as capture:
            with self.assertRaisesRegex(RuntimeError, "capture failed"):
                await cli.run_poc(self.args)
        self.assertEqual(capture.call_count, 3)
        self.assertEqual(self.peer.frames, [])
        self.assertTrue(self.peer.closed)

    async def test_cancel_mid_paste_stops_before_enter_or_subsequent_line(self):
        backend = cli.LinuxDesktopBackend(dry_run=False, enable_overlay=False)
        backend.wayland = True
        started = threading.Event()

        def type_first(*args):
            started.set()
            backend._cancel_input.wait(1)

        with patch.object(backend, "_run", side_effect=type_first) as run, patch("shutil.which", return_value="wtype"):
            task = asyncio.create_task(backend.execute_command({"type": "computer.text", "text": "one\ntwo\nthree"}))
            self.assertTrue(await asyncio.to_thread(started.wait, 1))
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
            run.assert_called_once_with(["wtype", "-s", "45", "--", "one"])
            self.assertFalse(backend._cancel_input.is_set())

    async def test_disconnect_lifts_a_drag_without_a_release_command(self):
        backend = cli.LinuxDesktopBackend(dry_run=False, enable_overlay=False)
        backend.wayland = True
        with patch.object(backend, "_ydotool") as tool:
            await backend.execute_command({"type": "computer.drag", "button": "left"})
            self.assertEqual(backend.held_buttons, {"left"})
            backend.reset_input()
            self.assertEqual([c.args for c in tool.call_args_list], [("click", "0x40"), ("click", "0x80")])
            self.assertFalse(backend.held_buttons)
