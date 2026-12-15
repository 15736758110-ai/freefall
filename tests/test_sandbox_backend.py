import asyncio
import unittest

from skydive_linux.cli import SandboxBackend, build_html


class TestSandboxBackend(unittest.TestCase):
    def test_two_step_click_transition_and_render(self) -> None:
        backend = SandboxBackend()
        self.assertEqual(backend.step, 1)

        jpg1 = backend.render_jpeg()
        self.assertTrue(jpg1.startswith(b"\xff\xd8"))

        # Move to Step 1 green button center (310, 360) and click
        status, _ = asyncio.run(
            backend.execute_command({"type": "computer.move", "x": {"absolute": 310}, "y": {"absolute": 360}})
        )
        self.assertEqual(status, "succeeded")
        self.assertEqual((backend.cursor_x, backend.cursor_y), (310, 360))

        status, _ = asyncio.run(backend.execute_command({"type": "computer.click", "button": "left"}))
        self.assertEqual(status, "succeeded")
        self.assertEqual(backend.step, 2)

        # Move to Step 2 blue button center (960, 480) and click
        asyncio.run(backend.execute_command({"type": "computer.move", "x": {"absolute": 960}, "y": {"absolute": 480}}))
        asyncio.run(backend.execute_command({"type": "computer.click", "button": "left"}))
        self.assertEqual(backend.step, 3)

        jpg3 = backend.render_jpeg()
        self.assertTrue(jpg3.startswith(b"\xff\xd8"))

    def test_build_html(self) -> None:
        html = build_html(1280, 720, use_mic=True)
        self.assertIn("negotiated: true, id: 0", html)
        self.assertIn("USE_MIC = true", html)


if __name__ == "__main__":
    unittest.main()
