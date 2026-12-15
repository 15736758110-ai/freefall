#!/usr/bin/env python3
"""
Transparent, click-through Wayland layer-shell overlay for Skydive annotations and status labels.

Reads newline-delimited JSON messages from stdin:
  {"op": "draw", "cmd": {...}}
  {"op": "clear"}
  {"op": "status", "text": "..."}
  {"op": "quit"}
"""

import argparse
import ctypes
import json
import math
import sys
import threading
from typing import Any

# Preload libgtk-layer-shell before libwayland-client is initialized by GTK
try:
    ctypes.CDLL("libgtk-layer-shell.so")
except OSError:
    pass

import cairo  # noqa: E402
import gi  # noqa: E402

gi.require_version("Gtk", "3.0")
gi.require_version("GtkLayerShell", "0.1")

from gi.repository import GLib, Gtk, GtkLayerShell  # noqa: E402

COLOR_MAP: dict[str, tuple[float, float, float, float]] = {
    "red": (1.0, 0.25, 0.25, 0.92),
    "green": (0.20, 0.85, 0.45, 0.92),
    "blue": (0.25, 0.58, 1.0, 0.92),
    "cyan": (0.15, 0.88, 0.95, 0.92),
    "yellow": (1.0, 0.85, 0.15, 0.92),
    "orange": (1.0, 0.55, 0.15, 0.92),
    "purple": (0.72, 0.35, 1.0, 0.92),
    "white": (1.0, 1.0, 1.0, 0.95),
    "black": (0.08, 0.08, 0.10, 0.90),
    "gray": (0.65, 0.68, 0.72, 0.88),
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


def extract_coord(val: Any) -> float:
    if isinstance(val, dict):
        if "absolute" in val:
            return float(val["absolute"])
        if "x" in val:
            return float(val["x"])
    if isinstance(val, (int, float)):
        return float(val)
    return 0.0


def extract_point(pt: Any) -> tuple[float, float]:
    if isinstance(pt, dict):
        return extract_coord(pt.get("x", 0)), extract_coord(pt.get("y", 0))
    if isinstance(pt, (list, tuple)) and len(pt) >= 2:
        return float(pt[0]), float(pt[1])
    return 0.0, 0.0


class SkydiveOverlayWindow(Gtk.Window):
    def __init__(self, stream_w: int, stream_h: int):
        super().__init__(type=Gtk.WindowType.TOPLEVEL)
        self.stream_w = max(1, stream_w)
        self.stream_h = max(1, stream_h)
        self.items: list[dict[str, Any]] = []
        self.status_text: str = ""

        GtkLayerShell.init_for_window(self)
        GtkLayerShell.set_namespace(self, "skydive-overlay")
        GtkLayerShell.set_layer(self, GtkLayerShell.Layer.OVERLAY)
        GtkLayerShell.set_keyboard_mode(self, GtkLayerShell.KeyboardMode.NONE)
        GtkLayerShell.set_exclusive_zone(self, -1)
        for edge in (
            GtkLayerShell.Edge.TOP,
            GtkLayerShell.Edge.BOTTOM,
            GtkLayerShell.Edge.LEFT,
            GtkLayerShell.Edge.RIGHT,
        ):
            GtkLayerShell.set_anchor(self, edge, True)

        self.set_app_paintable(True)
        self.set_decorated(False)
        screen = self.get_screen()
        visual = screen.get_rgba_visual()
        if visual is not None:
            self.set_visual(visual)

        self.drawing = Gtk.DrawingArea()
        self.drawing.connect("draw", self._on_draw)
        self.add(self.drawing)

        self.connect("realize", self._make_click_through)
        self.show_all()

    def _make_click_through(self, _widget: Gtk.Widget) -> None:
        empty = cairo.Region()
        self.input_shape_combine_region(empty)
        if self.get_window() is not None:
            self.get_window().input_shape_combine_region(empty, 0, 0)

    def handle_message(self, msg: dict[str, Any]) -> bool:
        op = msg.get("op")
        if op == "clear":
            self.items.clear()
        elif op == "status":
            self.status_text = str(msg.get("text") or "").strip()
        elif op == "draw":
            cmd = msg.get("cmd") or {}
            ctype = str(cmd.get("type") or "").lower()
            if ctype.endswith(".clear") or ctype == "clear" or ctype == "annotations.clear":
                self.items.clear()
            else:
                self.items.append(cmd)
                if len(self.items) > 200:
                    self.items = self.items[-200:]
        elif op == "quit":
            Gtk.main_quit()
            return False
        self.drawing.queue_draw()
        return False

    def _on_draw(self, widget: Gtk.Widget, cr: cairo.Context) -> bool:
        alloc = widget.get_allocation()
        w = max(1, alloc.width)
        h = max(1, alloc.height)
        sx = w / self.stream_w
        sy = h / self.stream_h

        # Fully transparent background
        cr.set_operator(cairo.OPERATOR_SOURCE)
        cr.set_source_rgba(0, 0, 0, 0)
        cr.paint()
        cr.set_operator(cairo.OPERATOR_OVER)

        for cmd in self.items:
            self._draw_item(cr, cmd, sx, sy)

        if self.status_text:
            self._draw_status_pill(cr, w, self.status_text)

        return False

    def _draw_status_pill(self, cr: cairo.Context, win_w: int, text: str) -> None:
        cr.select_font_face("Sans", cairo.FONT_SLANT_NORMAL, cairo.FONT_WEIGHT_BOLD)
        cr.set_font_size(20)
        ext = cr.text_extents(text)
        pad_x, pad_y = 22, 12
        bw = ext.width + pad_x * 2
        bh = ext.height + pad_y * 2
        bx = (win_w - bw) / 2.0
        by = 22.0
        r = bh / 2.0

        cr.new_sub_path()
        cr.arc(bx + bw - r, by + r, r, -math.pi / 2, math.pi / 2)
        cr.arc(bx + r, by + r, r, math.pi / 2, 3 * math.pi / 2)
        cr.close_path()
        cr.set_source_rgba(0.08, 0.11, 0.16, 0.88)
        cr.fill_preserve()
        cr.set_source_rgba(0.25, 0.82, 1.0, 0.9)
        cr.set_line_width(2.0)
        cr.stroke()

        cr.set_source_rgba(0.96, 0.98, 1.0, 0.98)
        cr.move_to(bx + pad_x - ext.x_bearing, by + pad_y - ext.y_bearing)
        cr.show_text(text)

    def _draw_item(self, cr: cairo.Context, cmd: dict[str, Any], sx: float, sy: float) -> None:
        ctype = str(cmd.get("type") or "").lower()
        short = ctype.split(".")[-1]
        r, g, b, a = parse_color(cmd.get("color"))
        line_w = float(cmd.get("width") or 4.0) * min(sx, sy)

        if short in ("box", "rect", "fill", "platter"):
            if "origin" in cmd and "size" in cmd:
                x, y = extract_point(cmd["origin"])
                rw = float(cmd["size"].get("width", 0))
                rh = float(cmd["size"].get("height", 0))
            elif "from" in cmd and "to" in cmd:
                x1, y1 = extract_point(cmd["from"])
                x2, y2 = extract_point(cmd["to"])
                x, y = min(x1, x2), min(y1, y2)
                rw, rh = abs(x2 - x1), abs(y2 - y1)
            else:
                x = extract_coord(cmd.get("x", 0))
                y = extract_coord(cmd.get("y", 0))
                rw = float(cmd.get("width_px") or cmd.get("w") or cmd.get("width") or 120)
                rh = float(cmd.get("height_px") or cmd.get("h") or cmd.get("height") or 60)
            cr.rectangle(x * sx, y * sy, rw * sx, rh * sy)
            if short in ("fill", "platter"):
                cr.set_source_rgba(r, g, b, 0.25 if short == "fill" else 0.72)
                cr.fill_preserve()
            cr.set_source_rgba(r, g, b, a)
            cr.set_line_width(max(2.0, line_w))
            cr.stroke()

            label = cmd.get("label") or cmd.get("title") or cmd.get("text") or cmd.get("label_text")
            if label:
                self._draw_label_text(cr, str(label), x * sx, max(24.0, y * sy - 8), (r, g, b, a))

        elif short == "line":
            x1, y1 = extract_point(cmd.get("from", [cmd.get("x1", 0), cmd.get("y1", 0)]))
            x2, y2 = extract_point(cmd.get("to", [cmd.get("x2", 0), cmd.get("y2", 0)]))
            cr.set_source_rgba(r, g, b, a)
            cr.set_line_width(max(2.0, line_w))
            cr.move_to(x1 * sx, y1 * sy)
            cr.line_to(x2 * sx, y2 * sy)
            cr.stroke()

        elif short == "circle":
            cx, cy = extract_point(cmd.get("center", [cmd.get("x", 0), cmd.get("y", 0)]))
            rad = float(cmd.get("radius") or 30.0) * min(sx, sy)
            cr.set_source_rgba(r, g, b, a)
            cr.set_line_width(max(2.0, line_w))
            cr.arc(cx * sx, cy * sy, rad, 0, 2 * math.pi)
            cr.stroke()

        elif short == "polyline":
            pts = cmd.get("points") or []
            if len(pts) >= 2:
                cr.set_source_rgba(r, g, b, a)
                cr.set_line_width(max(2.0, line_w))
                x0, y0 = extract_point(pts[0])
                cr.move_to(x0 * sx, y0 * sy)
                for pt in pts[1:]:
                    px, py = extract_point(pt)
                    cr.line_to(px * sx, py * sy)
                cr.stroke()

        elif short in ("label", "text", "text1"):
            x, y = extract_point(cmd.get("origin") or cmd)
            txt = str(cmd.get("text") or cmd.get("label_text") or cmd.get("title") or "")
            if txt:
                self._draw_label_text(cr, txt, x * sx, y * sy, (r, g, b, a))

    def _draw_label_text(
        self,
        cr: cairo.Context,
        text: str,
        x: float,
        y: float,
        color: tuple[float, float, float, float],
    ) -> None:
        cr.select_font_face("Sans", cairo.FONT_SLANT_NORMAL, cairo.FONT_WEIGHT_BOLD)
        cr.set_font_size(22)
        ext = cr.text_extents(text)
        pad = 8.0
        cr.set_source_rgba(0.06, 0.08, 0.12, 0.86)
        cr.rectangle(x - pad, y - ext.height - pad, ext.width + pad * 2, ext.height + pad * 2)
        cr.fill()
        cr.set_source_rgba(*color)
        cr.move_to(x - ext.x_bearing, y)
        cr.show_text(text)


def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("--stream-width", type=int, default=1720)
    p.add_argument("--stream-height", type=int, default=720)
    args = p.parse_args()

    win = SkydiveOverlayWindow(args.stream_width, args.stream_height)

    def stdin_reader() -> None:
        for line in sys.stdin:
            line = line.strip()
            if not line:
                continue
            try:
                msg = json.loads(line)
                GLib.idle_add(win.handle_message, msg)
            except Exception:
                pass
        GLib.idle_add(Gtk.main_quit)

    t = threading.Thread(target=stdin_reader, daemon=True)
    t.start()
    Gtk.main()


if __name__ == "__main__":
    main()
