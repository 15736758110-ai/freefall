import asyncio
import unittest
from unittest.mock import patch

from skydive_linux.cli import LinuxDesktopBackend, build_html
from skydive_linux.overlay import (
    apply_overlay_item,
    extract_point,
    extract_rect,
    extract_style,
    parse_color,
)


class FakeOverlay:
    def __init__(self) -> None:
        self.messages: list[dict] = []

    def send(self, payload: dict) -> None:
        self.messages.append(payload)

    def close(self) -> None:
        pass


class TestOverlayHelpers(unittest.TestCase):
    def test_parse_color_named_and_hex(self) -> None:
        self.assertEqual(parse_color("red")[0], 1.0)
        r, g, b, a = parse_color("#336699cc")
        self.assertAlmostEqual(r, 0x33 / 255.0)
        self.assertAlmostEqual(g, 0x66 / 255.0)
        self.assertAlmostEqual(b, 0x99 / 255.0)
        self.assertAlmostEqual(a, 0xCC / 255.0)

    def test_extract_style_nested_and_top_level(self) -> None:
        color, width = extract_style({"style": {"stroke": "orange", "width": 6}})
        self.assertEqual(color, parse_color("orange"))
        self.assertEqual(width, 6.0)

        color2, width2 = extract_style({"color": "green", "width": 2.5})
        self.assertEqual(color2, parse_color("green"))
        self.assertEqual(width2, 2.5)

    def test_extract_rect_variants(self) -> None:
        self.assertEqual(
            extract_rect({"origin": {"x": 10, "y": 20}, "size": {"width": 100, "height": 50}}),
            (10.0, 20.0, 100.0, 50.0),
        )
        self.assertEqual(
            extract_rect({"origin": [15, 25], "size": [80, 40]}),
            (15.0, 25.0, 80.0, 40.0),
        )
        self.assertEqual(
            extract_rect({"from": {"x": {"absolute": 200}, "y": {"absolute": 100}}, "to": {"x": 50, "y": 40}}),
            (50.0, 40.0, 150.0, 60.0),
        )

    def test_extract_point_and_apply_overlay_item(self) -> None:
        self.assertEqual(extract_point({"x": {"absolute": 42}, "y": {"absolute": 99}}), (42.0, 99.0))
        items: list[dict] = []
        items = apply_overlay_item(items, {"type": "box", "drawing_id": "d1", "x": 1, "y": 2})
        items = apply_overlay_item(items, {"type": "box", "drawing_id": "d1", "x": 9, "y": 9})
        self.assertEqual(len(items), 1)
        self.assertEqual(items[0]["x"], 9)
        items = apply_overlay_item(items, {"type": "annotations.clear"})
        self.assertEqual(items, [])


class TestLinuxBackendAndUi(unittest.TestCase):
    def test_build_html_manual_vs_auto_connect(self) -> None:
        manual = build_html(1720, 720, use_mic=True, auto_connect=False)
        self.assertIn("AUTO_CONNECT = false", manual)
        self.assertIn("Disconnected (click Connect to start)", manual)
        self.assertIn("connectBtn", manual)
        self.assertIn("disconnectBtn", manual)
        self.assertIn("testOverlayBtn", manual)
        self.assertIn("remoteAudio", manual)
        self.assertIn("clearAudioBtn", manual)
        self.assertIn("muteMicBtn", manual)

        auto = build_html(1280, 720, use_mic=False, auto_connect=True)
        self.assertIn("AUTO_CONNECT = true", auto)

    def test_linux_backend_commands_mocked(self) -> None:
        with patch.dict("os.environ", {"HYPRLAND_INSTANCE_SIGNATURE": "", "WAYLAND_DISPLAY": ""}, clear=False):
            backend = LinuxDesktopBackend(width=1280, height=720, dry_run=False, enable_overlay=False)
        backend.wayland = True
        backend.hyprland = False
        backend.overlay = FakeOverlay()  # type: ignore[assignment]

        calls: list[list[str]] = []

        def fake_run(argv: list[str], env: dict | None = None) -> None:
            calls.append(argv)

        backend._run = fake_run  # type: ignore[method-assign]

        with patch("shutil.which", side_effect=lambda name: f"/usr/bin/{name}"):
            # 1. Drawing commands route to overlay
            st, _ = asyncio.run(backend.execute_command({"type": "label", "at": {"x": 100, "y": 200}, "text": "Hello"}))
            self.assertEqual(st, "succeeded")
            self.assertEqual(backend.overlay.messages[-1]["op"], "draw")

            # 2. Hotkey spotlight triggers dms launcher
            asyncio.run(backend.execute_command({"type": "computer.hotkey", "name": "spotlight"}))
            self.assertIn(["dms", "ipc", "call", "launcher", "toggle"], calls)

            # 3. Hold ctrl + press l + release uses evdev keycodes (29 + 38)
            calls.clear()
            asyncio.run(backend.execute_command({"type": "computer.hold", "key": "ctrl"}))
            self.assertEqual(backend.held_modifiers, ["ctrl"])
            asyncio.run(backend.execute_command({"type": "computer.press", "character": "l"}))
            self.assertIn(["ydotool", "key", "29:1", "38:1", "38:0", "29:0"], calls)
            asyncio.run(backend.execute_command({"type": "computer.release"}))
            self.assertEqual(backend.held_modifiers, [])

            # 4. computer.text splits newline into Enter key press
            calls.clear()
            asyncio.run(backend.execute_command({"type": "computer.text", "text": "echo hi\n"}))
            self.assertEqual(calls[0], ["wtype", "--", "echo hi"])
            self.assertEqual(calls[1], ["ydotool", "key", "28:1", "28:0"])

            # 5. computer.inspect returns display/stream metadata
            st, out = asyncio.run(backend.execute_command({"type": "computer.inspect"}))
            self.assertEqual(st, "succeeded")
            self.assertIsNotNone(out)
            self.assertIn("stream=1280x720", out or "")

            # 6. computer.confirm shows warn status on overlay
            asyncio.run(backend.execute_command({"type": "computer.confirm", "title": "Delete file?"}))
            self.assertEqual(backend.overlay.messages[-1]["op"], "status")
            self.assertEqual(backend.overlay.messages[-1]["tone"], "warn")


if __name__ == "__main__":
    unittest.main()
