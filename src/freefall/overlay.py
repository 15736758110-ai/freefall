#!/usr/bin/env python3
"""
Transparent, click-through Wayland layer-shell overlay for Skydive annotations and status labels.

Reads newline-delimited JSON messages from stdin:
  {"op": "draw", "cmd": {...}}
  {"op": "clear"}
  {"op": "status", "text": "...", "tone": "info|warn|error"}
  {"op": "quit"}
"""

import argparse
import ctypes
import json
import math
import sys
import threading
from typing import Any

from .ink import InkLayer, parse_color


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


def extract_style(cmd: dict[str, Any]) -> tuple[tuple[float, float, float, float], float]:
    style = cmd.get("style") if isinstance(cmd.get("style"), dict) else {}
    color_name = (
        style.get("color")
        or style.get("stroke")
        or style.get("fill")
        or cmd.get("color")
        or cmd.get("stroke")
        or cmd.get("fill")
        or cmd.get("tint")
    )
    width_val = style.get("width", cmd.get("stroke_width"))
    if width_val is None and "height" not in cmd:
        width_val = cmd.get("width")
    try:
        line_w = float(width_val) if width_val is not None else 4.0
    except (TypeError, ValueError):
        line_w = 4.0
    return parse_color(color_name), line_w


def extract_rect(cmd: dict[str, Any]) -> tuple[float, float, float, float]:
    if "origin" in cmd and "size" in cmd:
        x, y = extract_point(cmd["origin"])
        sz = cmd["size"]
        if isinstance(sz, dict):
            rw = float(sz.get("width", 0))
            rh = float(sz.get("height", 0))
        elif isinstance(sz, (list, tuple)) and len(sz) >= 2:
            rw, rh = float(sz[0]), float(sz[1])
        else:
            rw, rh = 120.0, 60.0
        return x, y, rw, rh
    if "from" in cmd and "to" in cmd:
        x1, y1 = extract_point(cmd["from"])
        x2, y2 = extract_point(cmd["to"])
        return min(x1, x2), min(y1, y2), abs(x2 - x1), abs(y2 - y1)
    x = extract_coord(cmd.get("x", 0))
    y = extract_coord(cmd.get("y", 0))
    rw = float(cmd.get("width_px") or cmd.get("w") or cmd.get("width") or 120)
    rh = float(cmd.get("height_px") or cmd.get("h") or cmd.get("height") or 60)
    return x, y, rw, rh


def apply_overlay_item(items: list[dict[str, Any]], cmd: dict[str, Any], max_items: int = 200) -> list[dict[str, Any]]:
    ctype = str(cmd.get("type") or "").lower()
    if ctype.endswith(".clear") or ctype in ("clear", "annotations.clear"):
        return []
    drawing_id = cmd.get("drawing_id")
    if drawing_id is not None:
        items = [it for it in items if it.get("drawing_id") != drawing_id]
    items.append(cmd)
    if len(items) > max_items:
        items = items[-max_items:]
    return items


def _load_gtk_layer_shell() -> tuple[Any, Any, Any, Any]:
    # Preload libgtk-layer-shell before libwayland-client is initialized by GTK
    try:
        ctypes.CDLL("libgtk-layer-shell.so")
    except OSError:
        pass

    import cairo
    import gi

    gi.require_version("Gtk", "3.0")
    gi.require_version("GtkLayerShell", "0.1")

    from gi.repository import GLib, Gtk, GtkLayerShell

    return cairo, GLib, Gtk, GtkLayerShell


def run_overlay(stream_w: int, stream_h: int, monitor_point: tuple[int, int] | None = None) -> None:
    cairo, GLib, Gtk, GtkLayerShell = _load_gtk_layer_shell()
    if not GtkLayerShell.is_supported():
        raise RuntimeError("Wayland layer-shell is not supported")

    class FreefallOverlayWindow(Gtk.Window):
        def __init__(self, width: int, height: int):
            super().__init__(type=Gtk.WindowType.TOPLEVEL)
            self.stream_w = max(1, width)
            self.stream_h = max(1, height)
            self.items: list[dict[str, Any]] = []
            self.ink = InkLayer(self.stream_w, self.stream_h)
            self.status_text: str = ""
            self.status_tone: str = "info"

            GtkLayerShell.init_for_window(self)
            if monitor_point is not None:
                monitor = self.get_display().get_monitor_at_point(*monitor_point)
                GtkLayerShell.set_monitor(self, monitor)
            GtkLayerShell.set_namespace(self, "freefall-overlay")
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

        def _make_click_through(self, _widget: Any) -> None:
            empty = cairo.Region()
            self.input_shape_combine_region(empty)
            if self.get_window() is not None:
                self.get_window().input_shape_combine_region(empty, 0, 0)

        def handle_message(self, msg: dict[str, Any]) -> bool:
            op = msg.get("op")
            if op == "quit":
                Gtk.main_quit()
                return False
            try:
                self._apply(msg)
                self.drawing.queue_draw()
                print("ok", flush=True)
            except Exception as exc:
                print(f"Overlay rejected message: {exc}", file=sys.stderr, flush=True)
                print("error", flush=True)
            return False

        def _apply(self, msg: dict[str, Any]) -> None:
            op = msg.get("op")
            if op == "clear":
                self.items.clear()
                self.ink.clear()
            elif op == "status":
                self.status_text = str(msg.get("text") or "").strip()
                self.status_tone = str(msg.get("tone") or "info").strip().lower()
            elif op == "draw":
                cmd = msg.get("cmd") or {}
                short = cmd["type"].split(".")[-1]
                if short == "ink":
                    self.ink.apply(cmd)
                else:
                    if short == "clear":
                        self.ink.clear()
                    self.items = apply_overlay_item(self.items, cmd)
            else:
                raise ValueError(f"Unknown overlay operation {op}")

        def _on_draw(self, widget: Any, cr: Any) -> bool:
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
            self.ink.paint(cr, sx, sy)

            if self.status_text:
                self._draw_status_pill(cr, w, self.status_text, self.status_tone)

            return False

        def _draw_status_pill(self, cr: Any, win_w: int, text: str, tone: str) -> None:
            cr.select_font_face("Sans", cairo.FONT_SLANT_NORMAL, cairo.FONT_WEIGHT_BOLD)
            cr.set_font_size(20)
            ext = cr.text_extents(text)
            pad_x, pad_y = 22, 12
            bw = ext.width + pad_x * 2
            bh = ext.height + pad_y * 2
            bx = (win_w - bw) / 2.0
            by = 22.0
            r = bh / 2.0

            border = {
                "warn": (1.0, 0.72, 0.18, 0.95),
                "error": (1.0, 0.30, 0.30, 0.95),
            }.get(tone, (0.25, 0.82, 1.0, 0.90))

            cr.new_sub_path()
            cr.arc(bx + bw - r, by + r, r, -math.pi / 2, math.pi / 2)
            cr.arc(bx + r, by + r, r, math.pi / 2, 3 * math.pi / 2)
            cr.close_path()
            cr.set_source_rgba(0.08, 0.11, 0.16, 0.90)
            cr.fill_preserve()
            cr.set_source_rgba(*border)
            cr.set_line_width(2.5)
            cr.stroke()

            cr.set_source_rgba(0.96, 0.98, 1.0, 0.98)
            cr.move_to(bx + pad_x - ext.x_bearing, by + pad_y - ext.y_bearing)
            cr.show_text(text)

        def _draw_item(self, cr: Any, cmd: dict[str, Any], sx: float, sy: float) -> None:
            ctype = str(cmd.get("type") or "").lower()
            short = ctype.split(".")[-1]
            (r, g, b, a), raw_w = extract_style(cmd)
            line_w = max(2.0, raw_w * min(sx, sy))

            if short in ("box", "rect", "fill", "platter"):
                x, y, rw, rh = extract_rect(cmd)
                cr.rectangle(x * sx, y * sy, rw * sx, rh * sy)
                if short in ("fill", "platter"):
                    cr.set_source_rgba(r, g, b, 0.25 if short == "fill" else 0.72)
                    cr.fill_preserve()
                cr.set_source_rgba(r, g, b, a)
                cr.set_line_width(line_w)
                cr.stroke()

                label = cmd.get("label") or cmd.get("title") or cmd.get("text") or cmd.get("label_text")
                if label:
                    self._draw_label_text(cr, str(label), x * sx, max(28.0, y * sy - 10), (r, g, b, a))

            elif short == "line":
                x1, y1 = extract_point(cmd.get("from", [cmd.get("x1", 0), cmd.get("y1", 0)]))
                x2, y2 = extract_point(cmd.get("to", [cmd.get("x2", 0), cmd.get("y2", 0)]))
                cr.set_source_rgba(r, g, b, a)
                cr.set_line_width(line_w)
                cr.move_to(x1 * sx, y1 * sy)
                cr.line_to(x2 * sx, y2 * sy)
                cr.stroke()

            elif short == "circle":
                cx, cy = extract_point(cmd.get("center", [cmd.get("x", 0), cmd.get("y", 0)]))
                rad = float(cmd.get("radius") or 30.0) * min(sx, sy)
                cr.set_source_rgba(r, g, b, a)
                cr.set_line_width(line_w)
                cr.arc(cx * sx, cy * sy, rad, 0, 2 * math.pi)
                cr.stroke()

            elif short == "arc":
                cx, cy = extract_point(cmd.get("center", [cmd.get("x", 0), cmd.get("y", 0)]))
                rad = float(cmd.get("radius") or 30.0) * min(sx, sy)
                start_rad = math.radians(float(cmd.get("start_degrees") or 0.0))
                end_rad = math.radians(float(cmd.get("end_degrees") or 180.0))
                cr.set_source_rgba(r, g, b, a)
                cr.set_line_width(line_w)
                cr.arc(cx * sx, cy * sy, rad, start_rad, end_rad)
                cr.stroke()

            elif short == "polyline":
                pts = cmd.get("points") or (cmd.get("ink") or {}).get("points") or []
                if len(pts) >= 2:
                    cr.set_source_rgba(r, g, b, a)
                    cr.set_line_width(line_w)
                    x0, y0 = extract_point(pts[0])
                    cr.move_to(x0 * sx, y0 * sy)
                    for pt in pts[1:]:
                        px, py = extract_point(pt)
                        cr.line_to(px * sx, py * sy)
                    cr.stroke()

            elif short in ("label", "text", "text1"):
                anchor = cmd.get("at") or cmd.get("origin") or cmd
                x, y = extract_point(anchor)
                txt = str(cmd.get("text") or cmd.get("label_text") or cmd.get("title") or "")
                if txt:
                    self._draw_label_text(cr, txt, x * sx, y * sy, (r, g, b, a))

        def _draw_label_text(
            self,
            cr: Any,
            text: str,
            x: float,
            y: float,
            color: tuple[float, float, float, float],
        ) -> None:
            cr.select_font_face("Sans", cairo.FONT_SLANT_NORMAL, cairo.FONT_WEIGHT_BOLD)
            cr.set_font_size(22)
            ext = cr.text_extents(text)
            pad = 8.0
            cr.set_source_rgba(0.06, 0.08, 0.12, 0.88)
            cr.rectangle(x - pad, y - ext.height - pad, ext.width + pad * 2, ext.height + pad * 2)
            cr.fill()
            cr.set_source_rgba(*color)
            cr.move_to(x - ext.x_bearing, y)
            cr.show_text(text)

    win = FreefallOverlayWindow(stream_w, stream_h)
    print("ready", flush=True)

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


def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("--stream-width", type=int, default=1720)
    p.add_argument("--stream-height", type=int, default=720)
    p.add_argument("--monitor-point", type=int, nargs=2)
    args = p.parse_args()
    run_overlay(args.stream_width, args.stream_height, args.monitor_point)


if __name__ == "__main__":
    main()
