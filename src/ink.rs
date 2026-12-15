//! Ink is stored in video pixels, separately from the application and status layer.
use std::{
    collections::HashMap,
    f64::consts::{FRAC_PI_2, PI},
};

use anyhow::{Context as _, Result, bail, ensure};
use cairo::{Context, Format, ImageSurface, LineCap, LineJoin, Operator};
use pangocairo::{
    functions::{create_layout, show_layout},
    pango::{FontDescription, Layout, SCALE, WrapMode},
};
use serde_json::Value;

type Point = (f64, f64);

#[derive(Clone, Copy, Debug, PartialEq)]
struct Color(f64, f64, f64, f64);

impl Color {
    fn parse(name: &str) -> Self {
        let key = name.trim().to_ascii_lowercase();
        match key.as_str() {
            "red" => Self(1.0, 0.25, 0.25, 0.92),
            "green" => Self(0.20, 0.85, 0.45, 0.92),
            "blue" => Self(0.25, 0.58, 1.0, 0.92),
            "yellow" => Self(1.0, 0.85, 0.15, 0.92),
            "orange" => Self(1.0, 0.55, 0.15, 0.92),
            "purple" => Self(0.72, 0.35, 1.0, 0.92),
            "pink" => Self(1.0, 0.42, 0.72, 0.92),
            "magenta" => Self(0.95, 0.30, 0.85, 0.92),
            "white" => Self(1.0, 1.0, 1.0, 0.95),
            "black" => Self(0.08, 0.08, 0.10, 0.90),
            "gray" | "grey" => Self(0.65, 0.68, 0.72, 0.88),
            "primary" => Self(0.25, 0.75, 1.0, 0.95),
            "secondary" => Self(0.95, 0.65, 0.20, 0.90),
            hex if hex.starts_with('#')
                && matches!(hex.len(), 7 | 9)
                && hex[1..].bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                let component =
                    |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap() as f64 / 255.0;
                Self(
                    component(1),
                    component(3),
                    component(5),
                    if hex.len() == 9 { component(7) } else { 0.92 },
                )
            }
            _ => Self(0.15, 0.88, 0.95, 0.92),
        }
    }

    fn set(self, cr: &Context) {
        cr.set_source_rgba(self.0, self.1, self.2, self.3);
    }
}

fn coordinate(value: &Value, last: Option<f64>) -> Result<f64> {
    let (number, relative) = if let Some(delta) = value.get("relative") {
        (delta, true)
    } else if let Some(abs) = value.get("absolute") {
        (abs, false)
    } else {
        (
            value,
            value
                .as_str()
                .is_some_and(|s| s.trim().starts_with(['+', '-'])),
        )
    };
    let mut n = number
        .as_f64()
        .or_else(|| number.as_str()?.trim().parse().ok())
        .context("Invalid ink coordinate")?;
    if relative {
        n += last.context("Relative ink needs a previous point")?;
    }
    ensure!(
        n.is_finite() && n.abs() <= 1_000_000.0,
        "Invalid ink coordinate"
    );
    Ok(n)
}

fn point(value: &Value, previous: Option<Point>) -> Result<Point> {
    let pair = |x: &Value, y: &Value| -> Result<Point> {
        Ok((
            coordinate(x, previous.map(|p| p.0))?,
            coordinate(y, previous.map(|p| p.1))?,
        ))
    };
    match value {
        Value::String(s) => {
            let (x, y) = s.split_once(',').context("Expected x,y")?;
            pair(&Value::from(x), &Value::from(y))
        }
        Value::Array(a) if a.len() == 2 => pair(&a[0], &a[1]),
        Value::Object(_) => pair(&value["x"], &value["y"]),
        _ => bail!("Invalid point"),
    }
}

fn points(values: &Value, mut last: Option<Point>) -> Result<Vec<Point>> {
    let list = values.as_array().context("Missing points")?;
    ensure!(!list.is_empty(), "Ink needs at least one point");
    list.iter()
        .map(|v| {
            let next = point(v, last)?;
            last = Some(next);
            Ok(next)
        })
        .collect()
}

pub(crate) fn layout(cr: &Context, text: &str, size: f64, width: i32) -> Result<Layout> {
    ensure!(
        !text.contains('\0') && text.len() <= 64 * 1024,
        "Invalid display text"
    );
    let layout = create_layout(cr);
    let mut font = FontDescription::from_string("Sans Bold");
    font.set_absolute_size(size * f64::from(SCALE));
    layout.set_font_description(Some(&font));
    layout.set_wrap(WrapMode::WordChar);
    layout.set_width(width.max(1) * SCALE);
    layout.set_text(text);
    Ok(layout)
}

fn rounded_rect(cr: &Context, w: f64, h: f64, r: f64) {
    cr.new_sub_path();
    cr.arc(w - r, r, r, -FRAC_PI_2, 0.0);
    cr.arc(w - r, h - r, r, 0.0, FRAC_PI_2);
    cr.arc(r, h - r, r, FRAC_PI_2, PI);
    cr.arc(r, r, r, PI, 1.5 * PI);
    cr.close_path();
}

fn stroke(cr: &Context, path: &[Point]) -> Result<()> {
    cr.set_line_join(LineJoin::Round);
    cr.set_line_cap(LineCap::Round);
    cr.move_to(path[0].0, path[0].1);
    for &(x, y) in &path[usize::from(path.len() > 1)..] {
        cr.line_to(x, y);
    }
    cr.stroke()?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub enum Tone {
    Info,
    Warning,
    Error,
}

pub struct Ink {
    width: i32,
    height: i32,
    surface: Option<ImageSurface>,
    positions: HashMap<String, Point>,
    shapes: Vec<Value>,
    status: Option<(String, Tone)>,
}

pub fn is_drawing(kind: &str) -> bool {
    let short = kind.rsplit('.').next().unwrap_or_default();
    matches!(
        short,
        "ink"
            | "clear"
            | "box"
            | "rect"
            | "fill"
            | "platter"
            | "line"
            | "circle"
            | "arc"
            | "angle"
            | "polyline"
            | "label"
            | "text1"
            | "eraser"
            | "pen"
            | "pen2"
            | "pen3"
            | "pen4"
            | "pen5"
            | "pen6"
            | "pen7"
    ) || matches!(
        kind,
        "annotation.text" | "annotations.text" | "drawing.text"
    )
}

impl Ink {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width: width as i32,
            height: height as i32,
            surface: None,
            positions: HashMap::new(),
            shapes: vec![],
            status: None,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.width as u32, self.height as u32);
    }

    pub fn set_status(&mut self, text: String, tone: Tone) {
        self.status = (!text.trim().is_empty() && !text.contains('\0'))
            .then(|| (text.chars().take(500).collect(), tone));
    }

    pub fn apply(&mut self, cmd: &Value) -> Result<()> {
        let kind = cmd["type"].as_str().context("Missing drawing type")?;
        ensure!(is_drawing(kind), "Unsupported drawing type");
        let short = kind.rsplit('.').next().unwrap_or_default();
        match short {
            "clear" => {
                self.surface = None;
                self.positions.clear();
                self.shapes.clear();
            }
            "ink" => self.draw_ink(cmd, cmd["tool"].as_str().unwrap_or("pen"))?,
            "pen" | "pen2" | "pen3" | "pen4" | "pen5" | "pen6" | "pen7" | "eraser" => {
                self.draw_ink(cmd, short)?
            }
            "text1" if cmd["points"].is_array() => self.draw_ink(cmd, short)?,
            _ => {
                // Validate before storing a shape that must be replayable on every redraw.
                let scratch = ImageSurface::create(Format::ARgb32, 1, 1)?;
                self.draw_shape(&Context::new(&scratch)?, cmd)?;
                if !cmd["drawing_id"].is_null() {
                    self.shapes.retain(|s| s["drawing_id"] != cmd["drawing_id"]);
                }
                if self.shapes.len() >= 200 {
                    self.shapes.remove(0);
                }
                self.shapes.push(cmd.clone());
            }
        }
        Ok(())
    }

    fn draw_ink(&mut self, cmd: &Value, tool: &str) -> Result<()> {
        ensure!(
            matches!(
                tool,
                "pen" | "pen2" | "pen3" | "pen4" | "pen5" | "pen6" | "pen7" | "text1" | "eraser"
            ),
            "Unsupported ink tool: {tool}"
        );
        let size = cmd["size"]
            .as_f64()
            .unwrap_or(if tool == "text1" { 26.0 } else { 5.0 });
        ensure!(
            size > 0.0 && size <= 2.0 * f64::from(self.width.max(self.height)),
            "Invalid ink size"
        );
        let path = points(&cmd["points"], self.positions.get(tool).copied())?;
        let color = Color::parse(cmd["color"].as_str().unwrap_or("primary"));
        if self.surface.is_none() {
            self.surface = Some(ImageSurface::create(
                Format::ARgb32,
                self.width,
                self.height,
            )?);
        }
        let cr = Context::new(self.surface.as_ref().unwrap())?;
        if tool == "text1" {
            self.label(
                &cr,
                path[0],
                cmd["text"].as_str().context("Missing ink text")?,
                size,
                color,
            )?;
        } else {
            if tool == "eraser" {
                cr.set_operator(Operator::Clear);
            }
            color.set(&cr);
            cr.set_line_width(size);
            stroke(&cr, &path)?;
        }
        self.positions
            .insert(tool.to_owned(), *path.last().unwrap());
        Ok(())
    }

    fn label(
        &self,
        cr: &Context,
        (px, py): Point,
        text: &str,
        size: f64,
        color: Color,
    ) -> Result<()> {
        ensure!(!text.trim().is_empty(), "Empty ink text");
        let (w, h) = (f64::from(self.width), f64::from(self.height));
        let size = size.min(h / 2.0).min(w / 2.0);
        let pad = (size * 0.23).round().max(3.0);
        let layout = layout(cr, text, size, self.width - 2 * pad as i32)?;
        let (width, height) = layout.pixel_size();
        let (width, height) = (f64::from(width) + 2.0 * pad, f64::from(height.max(1)));
        // Keep a single label below an adjacent box. Move multiline answers up to fit.
        let room = if layout.line_count() == 1 {
            h.min((h - py).max(20.0))
        } else {
            h
        };
        let scale = 1.0f64.min(room / height).min(w / width);
        let x = (px.round() - pad * scale).min(w - width * scale).max(0.0);
        let y = py.round().min(h - height * scale).max(0.0);
        cr.save()?;
        cr.translate(x, y);
        cr.scale(scale, scale);
        rounded_rect(cr, width, height, pad.min(height / 2.0));
        let luma =
            0.2126 * color.0.powf(2.2) + 0.7152 * color.1.powf(2.2) + 0.0722 * color.2.powf(2.2);
        if luma < 0.18 {
            cr.set_source_rgba(0.97, 0.98, 1.0, 0.95);
        } else {
            cr.set_source_rgba(0.035, 0.055, 0.085, 0.97);
        }
        cr.fill()?;
        color.set(cr);
        cr.move_to(pad, 0.0);
        show_layout(cr, &layout);
        cr.restore()?;
        Ok(())
    }

    pub fn paint(&self, cr: &Context, width: i32, height: i32) -> Result<()> {
        cr.save()?;
        cr.scale(
            f64::from(width) / f64::from(self.width),
            f64::from(height) / f64::from(self.height),
        );
        for cmd in &self.shapes {
            self.draw_shape(cr, cmd)?;
        }
        if let Some(ink) = &self.surface {
            cr.set_source_surface(ink, 0.0, 0.0)?;
            cr.paint()?;
        }
        cr.restore()?;
        if let Some((text, tone)) = &self.status {
            let layout = layout(cr, text, 20.0, width - 64)?;
            let (w, h) = layout.pixel_size();
            let (w, h) = (f64::from(w + 44), f64::from(h + 24));
            cr.save()?;
            cr.translate((f64::from(width) - w) / 2.0, 22.0);
            rounded_rect(cr, w, h, (h / 2.0).min(24.0));
            cr.set_source_rgba(0.08, 0.11, 0.16, 0.90);
            cr.fill_preserve()?;
            let border = match tone {
                Tone::Warning => "orange",
                Tone::Error => "red",
                Tone::Info => "cyan",
            };
            Color::parse(border).set(cr);
            cr.set_line_width(2.5);
            cr.stroke()?;
            cr.set_source_rgb(0.96, 0.98, 1.0);
            cr.move_to(22.0, 12.0);
            show_layout(cr, &layout);
            cr.restore()?;
        }
        Ok(())
    }

    fn draw_shape(&self, cr: &Context, cmd: &Value) -> Result<()> {
        let short = cmd["type"]
            .as_str()
            .unwrap_or_default()
            .rsplit('.')
            .next()
            .unwrap_or_default();
        let style = &cmd["style"];
        let color = Color::parse(
            [
                &style["color"],
                &style["stroke"],
                &style["fill"],
                &cmd["color"],
                &cmd["stroke"],
                &cmd["fill"],
                &cmd["tint"],
            ]
            .into_iter()
            .find_map(Value::as_str)
            .unwrap_or("cyan"),
        );
        let line = style["width"]
            .as_f64()
            .or_else(|| cmd["stroke_width"].as_f64())
            .or_else(|| {
                cmd["height"]
                    .is_null()
                    .then(|| cmd["width"].as_f64())
                    .flatten()
            })
            .unwrap_or(4.0);
        let label = ["label", "title", "text", "label_text"]
            .iter()
            .find_map(|k| cmd[*k].as_str());
        cr.save()?;
        color.set(cr);
        cr.set_line_width(line.clamp(2.0, 512.0));
        match short {
            "box" | "rect" | "fill" | "platter" => {
                let (x, y, w, h) = rectangle(cmd)?;
                cr.rectangle(x, y, w, h);
                if matches!(short, "fill" | "platter") {
                    cr.set_source_rgba(
                        color.0,
                        color.1,
                        color.2,
                        if short == "fill" { 0.25 } else { 0.72 },
                    );
                    cr.fill_preserve()?;
                    color.set(cr);
                }
                cr.stroke()?;
                if let Some(text) = label {
                    self.label(cr, (x, y - 38.0), text, 20.0, color)?;
                }
            }
            "circle" | "arc" => {
                let (x, y) = point(cmd.get("center").unwrap_or(cmd), None)?;
                let r = cmd["radius"].as_f64().unwrap_or(30.0);
                ensure!(r > 0.0 && r <= 1_000_000.0, "Invalid radius");
                let (start, end) = if short == "circle" {
                    (0.0, 2.0 * PI)
                } else {
                    (
                        cmd["start_degrees"].as_f64().unwrap_or(0.0).to_radians(),
                        cmd["end_degrees"].as_f64().unwrap_or(180.0).to_radians(),
                    )
                };
                ensure!(
                    start.abs() <= 4.0 * PI && end.abs() <= 4.0 * PI,
                    "Invalid arc angles"
                );
                cr.arc(x, y, r, start, end);
                cr.stroke()?;
            }
            "line" => {
                let endpoint = |name: &str, x: &str, y: &str| -> Result<Point> {
                    if let Some(p) = cmd.get(name) {
                        point(p, None)
                    } else {
                        Ok((coordinate(&cmd[x], None)?, coordinate(&cmd[y], None)?))
                    }
                };
                stroke(
                    cr,
                    &[endpoint("from", "x1", "y1")?, endpoint("to", "x2", "y2")?],
                )?;
            }
            "polyline" | "angle" => {
                let path = points(cmd.get("points").unwrap_or(&cmd["ink"]["points"]), None)?;
                stroke(cr, &path)?;
            }
            "label" | "text" | "text1" => {
                let anchor = cmd.get("at").or_else(|| cmd.get("origin")).unwrap_or(cmd);
                self.label(
                    cr,
                    point(anchor, None)?,
                    label.context("Missing label")?,
                    cmd["size"].as_f64().unwrap_or(22.0).max(1.0),
                    color,
                )?;
            }
            _ => bail!("Unsupported shape: {short}"),
        }
        cr.restore()?;
        Ok(())
    }
}

fn rectangle(cmd: &Value) -> Result<(f64, f64, f64, f64)> {
    if let (Some(origin), Some(size)) = (cmd.get("origin"), cmd.get("size")) {
        let (x, y) = point(origin, None)?;
        let (w, h) = if size.is_object() {
            (
                coordinate(&size["width"], None)?,
                coordinate(&size["height"], None)?,
            )
        } else {
            point(size, None)?
        };
        Ok((x, y, w, h))
    } else if let (Some(from), Some(to)) = (cmd.get("from"), cmd.get("to")) {
        let (x, y) = point(from, None)?;
        let (a, b) = point(to, Some((x, y)))?;
        Ok((x.min(a), y.min(b), (x - a).abs(), (y - b).abs()))
    } else {
        let (x, y) = point(cmd, None)?;
        let dimension = |keys: [&str; 3], default: f64| {
            keys.iter()
                .find_map(|k| cmd[*k].as_f64())
                .unwrap_or(default)
                .clamp(-1_000_000.0, 1_000_000.0)
        };
        Ok((
            x,
            y,
            dimension(["width_px", "w", "width"], 120.0),
            dimension(["height_px", "h", "height"], 60.0),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn outline() -> Value {
        json!({"type":"computer.ink","tool":"pen","color":"cyan","size":6,
            "points":["156,288","464,288","464,436","156,436","156,288"]})
    }

    fn pixels(ink: &Ink) -> Result<Vec<u32>> {
        let image = ImageSurface::create(Format::ARgb32, ink.width, ink.height)?;
        ink.paint(&Context::new(&image)?, ink.width, ink.height)?;
        Ok(image
            .take_data()?
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_ne_bytes)
            .collect())
    }

    #[test]
    fn ink_coordinates_are_relative_per_tool_and_validate_before_drawing() -> Result<()> {
        assert_eq!(point(&json!("+20,-5"), Some((10.0, 12.0)))?, (30.0, 7.0));
        assert_eq!(
            point(
                &json!({"x":{"absolute":1},"y":{"relative":2}}),
                Some((3.0, 4.0))
            )?,
            (1.0, 6.0)
        );
        let mut ink = Ink::new(640, 480);
        for invalid in [
            json!([]),
            json!(["+1,+2"]),
            json!(["nan,0"]),
            json!(["3,4", "bad"]),
        ] {
            let mut cmd = outline();
            cmd["points"] = invalid;
            assert!(ink.apply(&cmd).is_err());
            assert!(ink.surface.is_none());
        }
        ink.apply(&outline())?;
        let mut cmd = json!({"type":"computer.ink","tool":"pen2","points":["+5,+2"]});
        assert!(ink.apply(&cmd).is_err());
        cmd["tool"] = json!("pen");
        ink.apply(&cmd)?;
        assert_eq!(ink.positions["pen"], (161.0, 290.0));
        Ok(())
    }

    #[test]
    fn label_preserves_box_edge_and_eraser_only_clears_ink() -> Result<()> {
        let mut ink = Ink::new(640, 480);
        ink.apply(&outline())?;
        let before = pixels(&ink)?;
        for (x, y) in [(156, 350), (464, 350), (300, 288), (300, 436)] {
            assert_ne!(before[y * 640 + x], 0);
        }
        ink.apply(&json!({"type":"computer.ink","tool":"text1","size":48,"points":["165,441"],"text":"TOTAL"}))?;
        let after = pixels(&ink)?;
        assert_eq!(&before[434 * 640..439 * 640], &after[434 * 640..439 * 640]);
        assert_ne!(before, after);
        ink.apply(&json!({"type":"computer.ink","tool":"eraser","size":500,"points":["130,330","490,330"]}))?;
        assert!(pixels(&ink)?.iter().all(|&p| p == 0));
        ink.apply(&outline())?;
        ink.apply(&json!({"type":"annotations.clear"}))?;
        assert!(ink.surface.is_none() && ink.positions.is_empty());
        Ok(())
    }

    #[test]
    fn reply_wraps_at_the_bottom_right_corner() -> Result<()> {
        let mut ink = Ink::new(340, 205);
        ink.apply(&json!({"type":"computer.ink","tool":"text1","size":28,"color":"cyan","points":["324,190"],"text":"A blue planet with an ocean beneath a sheet of ice."}))?;
        let image = pixels(&ink)?;
        let rows: Vec<_> = image
            .chunks(340)
            .enumerate()
            .filter(|(_, row)| row.iter().any(|p| p & 0xff > 150 && (p >> 8) & 0xff > 150))
            .map(|(y, _)| y)
            .collect();
        assert!(
            rows.len() > 45 && rows.last().unwrap() - rows[0] > 60 && *rows.last().unwrap() < 204
        );
        Ok(())
    }

    #[test]
    fn legacy_shape_geometry_and_replacement() -> Result<()> {
        assert_eq!(Color::parse("#336699cc"), Color(0.2, 0.4, 0.6, 0.8));
        assert_eq!(
            rectangle(&json!({"origin":[15,25],"size":[80,40]}))?,
            (15.0, 25.0, 80.0, 40.0)
        );
        assert_eq!(
            rectangle(&json!({"origin":{"x":10,"y":20},"size":{"width":100,"height":50}}))?,
            (10.0, 20.0, 100.0, 50.0)
        );
        assert_eq!(
            rectangle(&json!({"from":{"x":{"absolute":200},"y":100},"to":[50,40]}))?,
            (50.0, 40.0, 150.0, 60.0)
        );
        let mut ink = Ink::new(320, 180);
        for x in [5, 55] {
            ink.apply(&json!({"type":"box","x":x,"y":20,"style":{"stroke":"red","width":6},"drawing_id":"d1"}))?;
        }
        let image = pixels(&ink)?;
        assert_eq!(image[40 * 320 + 5], 0);
        assert!((image[40 * 320 + 55] >> 16) & 255 > 200);
        ink.apply(&json!({"type":"annotations.clear"}))?;
        assert!(ink.shapes.is_empty());
        Ok(())
    }
}
