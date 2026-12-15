"""Skydive screen ink in video-pixel coordinates."""

import io
import math
from typing import Any

import cairo
import gi
from PIL import Image

gi.require_versions({"Pango": "1.0", "PangoCairo": "1.0"})
from gi.repository import Pango, PangoCairo  # noqa: E402

COLOR_MAP: dict[str, tuple[float, float, float, float]] = {
    "red": (1.0, 0.25, 0.25, 0.92),
    "green": (0.20, 0.85, 0.45, 0.92),
    "blue": (0.25, 0.58, 1.0, 0.92),
    "cyan": (0.15, 0.88, 0.95, 0.92),
    "yellow": (1.0, 0.85, 0.15, 0.92),
    "orange": (1.0, 0.55, 0.15, 0.92),
    "purple": (0.72, 0.35, 1.0, 0.92),
    "pink": (1.0, 0.42, 0.72, 0.92),
    "magenta": (0.95, 0.30, 0.85, 0.92),
    "white": (1.0, 1.0, 1.0, 0.95),
    "black": (0.08, 0.08, 0.10, 0.90),
    "gray": (0.65, 0.68, 0.72, 0.88),
    "grey": (0.65, 0.68, 0.72, 0.88),
    "primary": (0.25, 0.75, 1.0, 0.95),
    "secondary": (0.95, 0.65, 0.20, 0.90),
}


def parse_color(name: Any, default: str = "cyan") -> tuple[float, float, float, float]:
    if isinstance(name, str):
        key = name.strip().lower()
        if key in COLOR_MAP:
            return COLOR_MAP[key]
        if key.startswith("#") and len(key) in (7, 9):
            try:
                r = int(key[1:3], 16) / 255.0
                g = int(key[3:5], 16) / 255.0
                b = int(key[5:7], 16) / 255.0
                a = int(key[7:9], 16) / 255.0 if len(key) == 9 else 0.92
                return (r, g, b, a)
            except ValueError:
                pass
    return COLOR_MAP[default]


Point = tuple[float, float]
PENS = {"pen", *[f"pen{i}" for i in range(2, 8)]}


def _coordinate(value: Any, last: float | None) -> float:
    if isinstance(value, dict):
        value = f"{float(value['relative']):+}" if "relative" in value else value["absolute"]
    relative = isinstance(value, str) and value.strip().startswith(("+", "-"))
    coord = float(value)
    if relative:
        if last is None:
            raise ValueError("Relative ink needs a previous point")
        coord += last
    if not math.isfinite(coord) or abs(coord) > 1_000_000:
        raise ValueError("Invalid ink coordinate")
    return coord


def ink_point(point: Any, previous: Point | None = None) -> Point:
    if isinstance(point, str):
        x, y = point.split(",")
    elif isinstance(point, dict):
        x, y = point["x"], point["y"]
    else:
        x, y = point
    return _coordinate(x, previous and previous[0]), _coordinate(y, previous and previous[1])


class InkLayer:
    """Accumulate strokes on a transparent surface, independent of the captured screen."""

    def __init__(self, width: int, height: int):
        self.width, self.height = width, height
        self.surface: cairo.ImageSurface | None = None
        self._rgba: Image.Image | None = None
        self.positions: dict[str, Point] = {}

    def clear(self) -> None:
        self.surface = self._rgba = None
        self.positions.clear()

    def apply(self, cmd: dict[str, Any]) -> None:
        if cmd["type"].split(".")[-1] == "clear":
            self.clear()
            return
        tool = cmd.get("tool", "pen")
        if tool not in PENS and tool not in ("text1", "eraser"):
            raise ValueError(f"Unsupported ink tool: {tool}")
        size = float(cmd.get("size") or (26 if tool == "text1" else 5))
        if not 0 < size <= max(self.width, self.height) * 2:
            raise ValueError("Invalid ink size")
        previous = self.positions.get(tool)
        points: list[Point] = []
        for point in cmd.get("points", []):
            previous = ink_point(point, previous)
            points.append(previous)
        if not points:
            raise ValueError("Ink needs at least one point")

        if self.surface is None:
            self.surface = cairo.ImageSurface(cairo.FORMAT_ARGB32, self.width, self.height)
        cr = cairo.Context(self.surface)
        color = parse_color(cmd.get("color"), "primary")
        if tool == "text1":
            self._text(cr, points[0], str(cmd.get("text") or ""), size, color)
        else:
            if tool == "eraser":
                cr.set_operator(cairo.OPERATOR_CLEAR)
            cr.set_source_rgba(*color)
            cr.set_line_width(size)
            cr.set_line_join(cairo.LINE_JOIN_ROUND)
            cr.set_line_cap(cairo.LINE_CAP_ROUND)
            cr.move_to(*points[0])
            for p in points[1:] or points:
                cr.line_to(*p)
            cr.stroke()
        self._rgba = None
        self.positions[tool] = points[-1]

    def _text(self, cr: cairo.Context, point: Point, text: str, size: float, color: tuple[float, ...]) -> None:
        if not text.strip() or "\0" in text:
            raise ValueError("Invalid ink text")
        size = min(size, self.height / 2, self.width / 2)
        pad = max(3, round(size * 0.23))
        layout = PangoCairo.create_layout(cr)
        layout.set_wrap(Pango.WrapMode.WORD_CHAR)
        layout.set_width(max(1, self.width - 2 * pad) * Pango.SCALE)
        layout.set_text(text, -1)
        font = Pango.FontDescription("Sans Bold")
        font.set_absolute_size(size * Pango.SCALE)
        layout.set_font_description(font)
        width, height = layout.get_pixel_size()
        # Keep single labels below nearby strokes. Move longer replies up instead of crushing the font.
        room = self.height
        if layout.get_line_count() == 1:
            room = min(room, max(20, self.height - point[1]))
        scale = min(1.0, room / max(1, height), self.width / (width + 2 * pad))
        box_w, box_h = (width + 2 * pad) * scale, height * scale
        x = max(0, min(round(point[0]) - pad * scale, self.width - box_w))
        y = max(0, min(round(point[1]), self.height - box_h))
        cr.translate(x, y)
        cr.scale(scale, scale)
        radius = min(pad, height / 2)
        right = width + 2 * pad - radius
        cr.arc(right, radius, radius, -math.pi / 2, 0)
        cr.arc(right, height - radius, radius, 0, math.pi / 2)
        cr.arc(radius, height - radius, radius, math.pi / 2, math.pi)
        cr.arc(radius, radius, radius, math.pi, 1.5 * math.pi)
        cr.close_path()
        luminance = sum(k * c**2.2 for k, c in zip((0.2126, 0.7152, 0.0722), color))
        if luminance < 0.18:
            cr.set_source_rgba(0.97, 0.98, 1, 0.95)
        else:
            cr.set_source_rgba(0.035, 0.055, 0.085, 0.97)
        cr.fill()
        cr.set_source_rgba(*color)
        cr.move_to(pad, 0)
        PangoCairo.show_layout(cr, layout)

    def paint(self, cr: cairo.Context, sx: float, sy: float) -> None:
        if self.surface is not None:
            cr.save()
            cr.scale(sx, sy)
            cr.set_source_surface(self.surface, 0, 0)
            cr.paint()
            cr.restore()

    def composite(self, frame: Image.Image) -> None:
        if self.surface is None:
            return
        if self._rgba is None:
            buf = io.BytesIO()
            self.surface.write_to_png(buf)
            self._rgba = Image.open(buf).convert("RGBA")
        frame.paste(self._rgba, mask=self._rgba)
