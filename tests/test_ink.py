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

    def test_label_below_a_box_preserves_its_bottom_edge(self):
        layer = InkLayer(640, 480)
        layer.apply(BOX)
        before = Image.new("RGB", (640, 480), "white")
        after = before.copy()
        layer.composite(before)
        layer.apply({**LABEL, "size": 48, "points": ["165,441"], "text": "TOTAL"})
        layer.composite(after)
        edge = (165, 434, 310, 439)
        self.assertEqual(before.crop(edge).tobytes(), after.crop(edge).tobytes())
        self.assertNotEqual(before.tobytes(), after.tobytes())

    def test_points_and_invalid_strokes(self):
        self.assertEqual(ink_point("+20,-5", (10, 12)), (30, 7))
        self.assertEqual(ink_point({"x": {"absolute": 1}, "y": {"relative": 2}}, (3, 4)), (1, 6))
        layer = InkLayer(640, 480)
        for points in [[], ["+1,+2"], ["nan,0"], ["3,4", "oops"]]:
            with self.assertRaises(ValueError):
                layer.apply({**BOX, "points": points})
            self.assertIsNone(layer.surface)

    def test_long_reply_wraps_and_stays_visible_at_screen_edge(self):
        layer = InkLayer(340, 205)
        layer.apply({**LABEL, "points": ["324,190"], "text": "A blue planet with an ocean beneath a sheet of ice."})
        frame = Image.new("RGB", (340, 205), "white")
        layer.composite(frame)
        rows = {i // 340 for i, (r, g, b) in enumerate(frame.get_flattened_data()) if r < 100 and g > 150 and b > 150}
        self.assertGreater(max(rows) - min(rows), 60)
        self.assertGreater(len(rows), 45)
        self.assertLess(max(rows), 204)
