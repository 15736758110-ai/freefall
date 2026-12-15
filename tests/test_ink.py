import asyncio
import io
import unittest

from PIL import Image

from freefall.cli import AndroidAdbBackend, SandboxBackend, build_session
from freefall.ink import InkLayer, ink_point

BOX = {
    "type": "computer.ink",
    "tool": "pen",
    "points": ["156,288", "464,288", "464,436", "156,436", "156,288"],
    "color": "cyan",
    "size": 6.0,
}
LABEL = {
    "type": "computer.ink",
    "tool": "text1",
    "points": ["160,250"],
    "color": "cyan",
    "size": 28,
    "text": "Hello World",
}


class TestInk(unittest.TestCase):
    def test_negotiate_ink_only_with_a_renderer(self):
        session = build_session(SandboxBackend(), "Draw a box", "low")
        self.assertEqual(session["computer"]["drawing"]["supported"], ["ink", "annotations.clear"])
        self.assertEqual(session["computer"]["command_extensions"], ["hangup"])
        self.assertNotIn("drawing", build_session(AndroidAdbBackend(), "", "low")["computer"])

    def test_live_ink_uses_the_screen_not_the_keyboard(self):
        b = SandboxBackend()
        for cmd in (BOX, LABEL):
            self.assertEqual(asyncio.run(b.execute_command(cmd)), ("succeeded", None))
        self.assertEqual(b.typed_text, "")
        frame = Image.open(io.BytesIO(b.render_jpeg()))
        for x, y in [(156, 350), (464, 350), (300, 288), (300, 436)]:
            r, g, blue = frame.getpixel((x, y))
            self.assertTrue(r < 100 and g > 150 and blue > 150, (x, y, r, g, blue))
        label = frame.crop((160, 250, 380, 283))
        self.assertGreater(sum(r < 100 and g > 150 and b > 150 for r, g, b in label.get_flattened_data()), 250)
        asyncio.run(b.execute_command({"type": "computer.text", "text": "Typed"}))
        self.assertEqual(b.typed_text, "Typed")

    def test_erase_and_clear_preserve_the_desktop(self):
        layer = InkLayer(640, 480)
        layer.apply(BOX)
        layer.apply(LABEL)
        layer.apply({"type": "computer.ink", "tool": "eraser", "size": 500, "points": ["130,330", "490,330"]})
        original = Image.new("RGB", (640, 480), "#334455")
        frame = original.copy()
        layer.composite(frame)
        self.assertEqual(frame.tobytes(), original.tobytes())
        layer.apply(LABEL)
        layer.composite(frame)
        self.assertNotEqual(frame.tobytes(), original.tobytes())
        layer.apply({"type": "annotations.clear"})
        self.assertIsNone(layer.surface)
        self.assertEqual(layer.positions, {})

    def test_points_and_invalid_strokes(self):
        self.assertEqual(ink_point("+20,-5", (10, 12)), (30, 7))
        self.assertEqual(ink_point({"x": {"absolute": 1}, "y": {"relative": 2}}, (3, 4)), (1, 6))
        layer = InkLayer(640, 480)
        for points in [[], ["+1,+2"], ["nan,0"], ["3,4", "oops"]]:
            with self.assertRaises(ValueError):
                layer.apply({**BOX, "points": points})
            self.assertIsNone(layer.surface)
