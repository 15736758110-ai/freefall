//! Ink is stored in video pixels, separately from the application and status layer.
use std::{
    collections::HashMap,
    f64::consts::{FRAC_PI_2, PI},
    sync::{Mutex, OnceLock},
    time::Instant,
};

use anyhow::{Context as _, Result, bail, ensure};
use cosmic_text::{
    Attrs, Buffer, Color as TextColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight,
    Wrap,
};
use serde_json::Value;
use tiny_skia::{
    BlendMode, Color as SkiaColor, FillRule, FilterQuality, LineCap, LineJoin, Paint, Path,
    PathBuilder, Pixmap, PixmapPaint, Rect, Stroke, Transform,
};

mod card;
use card::{Card, draw_cards};

type Point = (f64, f64);

struct TextEngine {
    font_system: FontSystem,
    swash_cache: SwashCache,
}

#[cfg(windows)]
pub(crate) fn prepare_fonts() {
    text_engine();
}

fn text_engine() -> &'static Mutex<TextEngine> {
    static ENGINE: OnceLock<Mutex<TextEngine>> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let mut font_system = FontSystem::new();
        let has_sans = font_system
            .db()
            .query(&cosmic_text::fontdb::Query {
                families: &[Family::SansSerif],
                ..Default::default()
            })
            .is_some();
        if let Some(ubuntu) = eframe::egui::FontDefinitions::default()
            .font_data
            .get("Ubuntu-Light")
        {
            font_system
                .db_mut()
                .load_font_data(ubuntu.font.as_ref().as_ref().to_vec());
            if !has_sans {
                font_system.db_mut().set_sans_serif_family("Ubuntu");
            }
        }
        Mutex::new(TextEngine {
            font_system,
            swash_cache: SwashCache::new(),
        })
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Color(
    pub(crate) f64,
    pub(crate) f64,
    pub(crate) f64,
    pub(crate) f64,
);

impl Color {
    pub(crate) fn parse(name: &str) -> Self {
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

    pub(crate) fn to_skia(self) -> SkiaColor {
        SkiaColor::from_rgba(self.0 as f32, self.1 as f32, self.2 as f32, self.3 as f32)
            .unwrap_or(SkiaColor::TRANSPARENT)
    }

    fn label_colors(self) -> (Self, Self) {
        let luma =
            0.2126 * self.0.powf(2.2) + 0.7152 * self.1.powf(2.2) + 0.0722 * self.2.powf(2.2);
        if luma < 0.18 {
            (Self(0.97, 0.98, 1.0, 0.95), Self(0.08, 0.08, 0.10, 1.0))
        } else {
            (Self(0.0, 0.0, 0.0, 1.0), Self(1.0, 1.0, 1.0, 1.0))
        }
    }

    fn to_text_color(self) -> TextColor {
        let byte = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        TextColor::rgba(byte(self.0), byte(self.1), byte(self.2), byte(self.3))
    }

    pub(crate) fn paint(self) -> Paint<'static> {
        let mut paint = Paint::default();
        paint.set_color(self.to_skia());
        paint.anti_alias = true;
        paint
    }
}

pub(crate) fn pixmap_to_bgra(pixmap: &Pixmap) -> Vec<u8> {
    let src = pixmap.data();
    let mut dst = Vec::with_capacity(src.len());
    for &[r, g, b, a] in src.as_chunks::<4>().0 {
        dst.extend_from_slice(&[b, g, r, a]);
    }
    dst
}

fn blend_pixel(pixmap: &mut Pixmap, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
    if a == 0 || x < 0 || y < 0 {
        return;
    }
    let (ux, uy) = (x as u32, y as u32);
    if ux >= pixmap.width() || uy >= pixmap.height() {
        return;
    }
    let idx = ((uy * pixmap.width() + ux) * 4) as usize;
    let dst = &mut pixmap.data_mut()[idx..idx + 4];
    let sa = u32::from(a);
    let inv = 255 - sa;
    let sr = (u32::from(r) * sa + 127) / 255;
    let sg = (u32::from(g) * sa + 127) / 255;
    let sb = (u32::from(b) * sa + 127) / 255;
    dst[0] = (sr + (u32::from(dst[0]) * inv + 127) / 255).min(255) as u8;
    dst[1] = (sg + (u32::from(dst[1]) * inv + 127) / 255).min(255) as u8;
    dst[2] = (sb + (u32::from(dst[2]) * inv + 127) / 255).min(255) as u8;
    dst[3] = (sa + (u32::from(dst[3]) * inv + 127) / 255).min(255) as u8;
}

pub(crate) struct TextBlock {
    buffer: Buffer,
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) line_count: usize,
}

impl TextBlock {
    pub(crate) fn new(text: &str, size: f64, max_width: i32) -> Result<Self> {
        Self::styled(text, size, max_width, Weight::BOLD, 1.25)
    }

    fn styled(text: &str, size: f64, max_width: i32, weight: Weight, spacing: f64) -> Result<Self> {
        ensure!(
            !text.contains('\0') && text.len() <= 64 * 1024,
            "Invalid display text"
        );
        let font_size = (size as f32).max(1.0);
        let line_height = ((size * spacing).ceil() as f32).max(font_size + 1.0);
        let mut engine = text_engine().lock().unwrap();
        let mut buffer = Buffer::new(
            &mut engine.font_system,
            Metrics::new(font_size, line_height),
        );
        let mut borrowed = buffer.borrow_with(&mut engine.font_system);
        borrowed.set_wrap(Wrap::WordOrGlyph);
        borrowed.set_size(Some(max_width.max(1) as f32), None);
        let attrs = Attrs::new().family(Family::SansSerif).weight(weight);
        borrowed.set_text(text, &attrs, Shaping::Advanced, None);
        borrowed.shape_until_scroll(false);

        let mut max_w = 0.0f32;
        let mut total_h = 0.0f32;
        let mut line_count = 0usize;
        for run in buffer.layout_runs() {
            max_w = max_w.max(run.line_w);
            total_h = total_h.max(run.line_top + run.line_height);
            line_count += 1;
        }
        Ok(Self {
            buffer,
            width: max_w.ceil().max(1.0) as i32,
            height: total_h.ceil().max(1.0) as i32,
            line_count: line_count.max(1),
        })
    }

    pub(crate) fn draw(&mut self, pixmap: &mut Pixmap, ox: i32, oy: i32, color: Color) {
        let mut engine = text_engine().lock().unwrap();
        let TextEngine {
            font_system,
            swash_cache,
        } = &mut *engine;
        self.buffer.draw(
            font_system,
            swash_cache,
            color.to_text_color(),
            |x, y, w, h, c| {
                let (r, g, b, a) = c.as_rgba_tuple();
                if a == 0 {
                    return;
                }
                for dy in 0..h as i32 {
                    for dx in 0..w as i32 {
                        blend_pixel(pixmap, ox + x + dx, oy + y + dy, r, g, b, a);
                    }
                }
            },
        );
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

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.max(0.0).min(w / 2.0).min(h / 2.0);
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn arc_path(cx: f64, cy: f64, r: f64, start: f64, end: f64) -> Option<Path> {
    let sweep = end - start;
    if sweep.abs() >= 2.0 * PI - 1e-4 {
        return PathBuilder::from_circle(cx as f32, cy as f32, r as f32);
    }
    let segments = ((sweep.abs() / FRAC_PI_2).ceil() as usize).max(1);
    let step = sweep / segments as f64;
    let alpha = (4.0 / 3.0) * (step / 4.0).tan();
    let mut pb = PathBuilder::new();
    let mut a = start;
    pb.move_to((cx + r * a.cos()) as f32, (cy + r * a.sin()) as f32);
    for _ in 0..segments {
        let next = a + step;
        let (sa, ca) = a.sin_cos();
        let (sn, cn) = next.sin_cos();
        let x1 = cx + r * (ca - alpha * sa);
        let y1 = cy + r * (sa + alpha * ca);
        let x2 = cx + r * (cn + alpha * sn);
        let y2 = cy + r * (sn - alpha * cn);
        let x3 = cx + r * cn;
        let y3 = cy + r * sn;
        pb.cubic_to(
            x1 as f32, y1 as f32, x2 as f32, y2 as f32, x3 as f32, y3 as f32,
        );
        a = next;
    }
    pb.finish()
}

fn polyline(path: &[Point]) -> Result<Path> {
    let mut pb = PathBuilder::new();
    let (x0, y0) = path[0];
    pb.move_to(x0 as f32, y0 as f32);
    if path.len() == 1 {
        // Zero-length segment with round cap draws a dot, matching Cairo's line_to(x0, y0).
        pb.line_to(x0 as f32 + 0.01, y0 as f32);
    } else {
        for &(x, y) in &path[1..] {
            pb.line_to(x as f32, y as f32);
        }
    }
    pb.finish().context("Invalid ink path")
}

fn round_stroke(width: f32) -> Stroke {
    Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }
}

fn empty(surface: &Pixmap) -> bool {
    surface.pixels().iter().all(|p| p.alpha() == 0)
}

struct Eraser {
    path: Path,
    stroke: Stroke,
    paint: Paint<'static>,
}

impl Eraser {
    fn apply(&self, surface: &mut Pixmap, offset: Transform) {
        surface.stroke_path(&self.path, &self.paint, &self.stroke, offset, None);
    }

    fn erase_card(&self, surface: &mut Pixmap, offset: Transform) -> bool {
        // Clear can only reduce alpha. Compare the affected rows without copying the surface.
        let radius = self.stroke.width / 2.0;
        let canvas =
            Rect::from_xywh(0.0, 0.0, surface.width() as f32, surface.height() as f32).unwrap();
        let Some(area) = self
            .path
            .bounds()
            .outset(radius, radius)
            .and_then(|bounds| bounds.transform(offset))
            .and_then(|bounds| bounds.intersect(&canvas))
            .and_then(|bounds| bounds.round_out())
        else {
            return false;
        };
        let alpha = |image: &Pixmap| {
            let stride = image.width() as usize;
            image.pixels()[area.top() as usize * stride..area.bottom() as usize * stride]
                .chunks_exact(stride)
                .flat_map(|row| &row[area.left() as usize..area.right() as usize])
                .map(|p| u64::from(p.alpha()))
                .sum::<u64>()
        };
        let before = alpha(surface);
        self.apply(surface, offset);
        before != alpha(surface)
    }
}

fn draw_raster(canvas: &mut Pixmap, layer: &Pixmap, transform: Transform) {
    canvas.draw_pixmap(
        0,
        0,
        layer.as_ref(),
        &PixmapPaint {
            quality: FilterQuality::Bilinear,
            ..Default::default()
        },
        transform,
        None,
    );
}

#[derive(Clone, Copy, Debug)]
pub enum Tone {
    Info,
    Warning,
    Error,
}

enum Layer {
    Raster(Pixmap),
    Cards(Vec<Card>),
}

impl Layer {
    fn paint(&self, canvas: &mut Pixmap, transform: Transform, now: Option<Instant>) -> Result<()> {
        match self {
            Self::Raster(pixels) => draw_raster(canvas, pixels, transform),
            Self::Cards(cards) => draw_cards(cards, canvas, transform, now)?,
        }
        Ok(())
    }
}

pub struct Ink {
    width: i32,
    height: i32,
    layers: Vec<Layer>,
    can_stack: bool,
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
            layers: vec![],
            can_stack: false,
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
                self.layers.clear();
                self.positions.clear();
                self.shapes.clear();
            }
            "ink" => return self.draw_ink(cmd, cmd["tool"].as_str().unwrap_or("pen")),
            "pen" | "pen2" | "pen3" | "pen4" | "pen5" | "pen6" | "pen7" | "eraser" => {
                return self.draw_ink(cmd, short);
            }
            "text1" if cmd["points"].is_array() => return self.draw_ink(cmd, short),
            _ => {
                // Validate before storing a shape that must be replayable on every redraw.
                let mut scratch =
                    Pixmap::new(1, 1).context("Failed to allocate scratch surface")?;
                self.draw_shape(&mut scratch, Transform::identity(), cmd)?;
                if !cmd["drawing_id"].is_null() {
                    self.shapes.retain(|s| s["drawing_id"] != cmd["drawing_id"]);
                }
                if self.shapes.len() >= 200 {
                    self.shapes.remove(0);
                }
                self.shapes.push(cmd.clone());
            }
        }
        self.can_stack = false;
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
        if tool == "text1" {
            let text = cmd["text"].as_str().context("Missing ink text")?;
            self.add_card(path[0], size, color, text)?;
        } else if tool == "eraser" {
            let eraser = Eraser {
                path: polyline(&path)?,
                stroke: round_stroke(size as f32),
                paint: Paint {
                    blend_mode: BlendMode::Clear,
                    ..Paint::default()
                },
            };
            self.compact(Instant::now(), false)?;
            for layer in &mut self.layers {
                match layer {
                    Layer::Raster(pixels) => eraser.apply(pixels, Transform::identity()),
                    Layer::Cards(cards) => {
                        for card in cards.iter_mut() {
                            card.erase(&path, &eraser)?;
                        }
                        cards.retain(|card| !card.empty());
                    }
                }
            }
            self.layers.retain(|layer| match layer {
                Layer::Raster(pixels) => !empty(pixels),
                Layer::Cards(cards) => !cards.is_empty(),
            });
        } else {
            let path = polyline(&path)?;
            self.compact(Instant::now(), false)?;
            let draw = |pixels: &mut Pixmap| {
                pixels.stroke_path(
                    &path,
                    &color.paint(),
                    &round_stroke(size as f32),
                    Transform::identity(),
                    None,
                );
            };
            if let Some(Layer::Raster(pixels)) = self.layers.last_mut() {
                draw(pixels);
            } else {
                let mut pixels = self.surface()?;
                draw(&mut pixels);
                self.layers.push(Layer::Raster(pixels));
            }
        }
        self.can_stack = tool == "text1";
        self.positions
            .insert(tool.to_owned(), *path.last().unwrap());
        Ok(())
    }

    fn surface(&self) -> Result<Pixmap> {
        Pixmap::new(self.width as u32, self.height as u32).context("Failed to allocate ink surface")
    }

    fn compact(&mut self, now: Instant, keep_last: bool) -> Result<()> {
        // Only a settled prefix can move below the remaining animations and pen strokes.
        let settled = |card: &Card| !card.live().is_some_and(|reply| reply.animating(now));
        if let Some(Layer::Cards(cards)) = self.layers.first() {
            if (keep_last && self.layers.len() == 1 && cards.len() == 1) || !settled(&cards[0]) {
                return Ok(());
            }
            self.layers.insert(0, Layer::Raster(self.surface()?));
        }
        let Some((Layer::Raster(pixels), rest)) = self.layers.split_first_mut() else {
            return Ok(());
        };
        let mut end = 1;
        let last = rest.len();
        for layer in rest {
            if let Layer::Cards(cards) = layer {
                let keep = keep_last && end == last;
                let count = cards[..cards.len() - usize::from(keep)]
                    .iter()
                    .take_while(|card| settled(card))
                    .count();
                if count == 0 {
                    break;
                }
                draw_cards(&cards[..count], pixels, Transform::identity(), None)?;
                if count < cards.len() {
                    cards.drain(..count);
                    break;
                }
            } else {
                layer.paint(pixels, Transform::identity(), None)?;
            }
            end += 1;
        }
        self.layers.drain(1..end);
        Ok(())
    }

    pub fn paint(&self, pixmap: &mut Pixmap, width: i32, height: i32) -> Result<()> {
        self.paint_at(pixmap, width, height, None)
    }

    #[cfg(any(target_os = "linux", test))]
    pub fn paint_animated(
        &mut self,
        pixmap: &mut Pixmap,
        width: i32,
        height: i32,
        now: Instant,
    ) -> Result<bool> {
        self.compact(now, self.can_stack)?;
        self.paint_at(pixmap, width, height, Some(now))?;
        Ok(self.is_animating(now))
    }

    #[cfg(any(target_os = "linux", test))]
    pub fn is_animating(&self, now: Instant) -> bool {
        self.layers.iter().any(|layer| {
            matches!(layer, Layer::Cards(cards)
                if cards.iter().filter_map(Card::live).any(|card| card.animating(now)))
        })
    }

    fn paint_at(
        &self,
        pixmap: &mut Pixmap,
        width: i32,
        height: i32,
        now: Option<Instant>,
    ) -> Result<()> {
        let sx = f32::from(width as u16) / self.width as f32;
        let sy = f32::from(height as u16) / self.height as f32;
        let scale = Transform::from_scale(sx, sy);
        for cmd in &self.shapes {
            self.draw_shape(pixmap, scale, cmd)?;
        }
        for layer in &self.layers {
            layer.paint(pixmap, scale, now)?;
        }
        if let Some((text, tone)) = &self.status {
            let mut block = TextBlock::new(text, 20.0, width - 64)?;
            let w = (block.width + 44) as f32;
            let h = (block.height + 24) as f32;
            let x = (width as f32 - w) / 2.0;
            let y = 22.0f32;
            if let Some(pill) = rounded_rect_path(x, y, w, h, (h / 2.0).min(24.0)) {
                let fill = Color(0.08, 0.11, 0.16, 0.90).paint();
                pixmap.fill_path(&pill, &fill, FillRule::Winding, Transform::identity(), None);
                let border = match tone {
                    Tone::Warning => "orange",
                    Tone::Error => "red",
                    Tone::Info => "cyan",
                };
                let stroke_paint = Color::parse(border).paint();
                let stroke = Stroke {
                    width: 2.5,
                    ..Default::default()
                };
                pixmap.stroke_path(&pill, &stroke_paint, &stroke, Transform::identity(), None);
            }
            block.draw(
                pixmap,
                (x + 22.0).round() as i32,
                (y + 12.0).round() as i32,
                Color(0.96, 0.98, 1.0, 1.0),
            );
        }
        Ok(())
    }

    fn draw_shape(&self, pixmap: &mut Pixmap, transform: Transform, cmd: &Value) -> Result<()> {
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
            .unwrap_or(4.0)
            .clamp(2.0, 512.0) as f32;
        let label = ["label", "title", "text", "label_text"]
            .iter()
            .find_map(|k| cmd[*k].as_str());
        let stroke_paint = color.paint();
        let stroke = round_stroke(line);
        match short {
            "box" | "rect" | "fill" | "platter" => {
                let (x, y, w, h) = rectangle(cmd)?;
                let (rx, ry, rw, rh) = (
                    x.min(x + w) as f32,
                    y.min(y + h) as f32,
                    w.abs() as f32,
                    h.abs() as f32,
                );
                if let Some(rect) = Rect::from_xywh(rx, ry, rw, rh) {
                    let path = PathBuilder::from_rect(rect);
                    if matches!(short, "fill" | "platter") {
                        let fill_paint = Color(
                            color.0,
                            color.1,
                            color.2,
                            if short == "fill" { 0.25 } else { 0.72 },
                        )
                        .paint();
                        pixmap.fill_path(&path, &fill_paint, FillRule::Winding, transform, None);
                    }
                    pixmap.stroke_path(&path, &stroke_paint, &stroke, transform, None);
                    if let Some(text) = label {
                        draw_label(
                            pixmap,
                            transform,
                            self.width,
                            self.height,
                            LabelAnchor::Box {
                                rect,
                                half_stroke: line / 2.0,
                            },
                            text,
                            20.0,
                            color,
                        )?;
                    }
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
                if let Some(path) = arc_path(x, y, r, start, end) {
                    pixmap.stroke_path(&path, &stroke_paint, &stroke, transform, None);
                }
            }
            "line" => {
                let endpoint = |name: &str, x: &str, y: &str| -> Result<Point> {
                    if let Some(p) = cmd.get(name) {
                        point(p, None)
                    } else {
                        Ok((coordinate(&cmd[x], None)?, coordinate(&cmd[y], None)?))
                    }
                };
                let path = polyline(&[endpoint("from", "x1", "y1")?, endpoint("to", "x2", "y2")?])?;
                pixmap.stroke_path(&path, &stroke_paint, &stroke, transform, None);
            }
            "polyline" | "angle" => {
                let path = points(cmd.get("points").unwrap_or(&cmd["ink"]["points"]), None)?;
                pixmap.stroke_path(&polyline(&path)?, &stroke_paint, &stroke, transform, None);
            }
            "label" | "text" | "text1" => {
                let anchor = cmd.get("at").or_else(|| cmd.get("origin")).unwrap_or(cmd);
                draw_label(
                    pixmap,
                    transform,
                    self.width,
                    self.height,
                    LabelAnchor::At(point(anchor, None)?),
                    label.context("Missing label")?,
                    cmd["size"].as_f64().unwrap_or(22.0).max(1.0),
                    color,
                )?;
            }
            _ => bail!("Unsupported shape: {short}"),
        }
        Ok(())
    }
}

fn shadow_depth(size: f32) -> f32 {
    (size * 0.15).round().max(1.0)
}

fn draw_background(
    pixmap: &mut Pixmap,
    transform: Transform,
    width: f32,
    height: f32,
    radius: f32,
    shadow: f32,
    fill: Color,
) {
    if let Some(bg) = rounded_rect_path(0.0, 0.0, width, height, radius) {
        for (offset, opacity) in [(1.0, 0.03), (0.75, 0.04), (0.5, 0.05), (0.25, 0.06)] {
            pixmap.fill_path(
                &bg,
                &Color(0.0, 0.0, 0.0, opacity).paint(),
                FillRule::Winding,
                transform.pre_translate(0.0, shadow * offset),
                None,
            );
        }
        pixmap.fill_path(&bg, &fill.paint(), FillRule::Winding, transform, None);
    }
}

enum LabelAnchor {
    At(Point),
    Box { rect: Rect, half_stroke: f32 },
}

#[allow(clippy::too_many_arguments)]
fn draw_label(
    pixmap: &mut Pixmap,
    transform: Transform,
    canvas_w: i32,
    canvas_h: i32,
    anchor: LabelAnchor,
    text: &str,
    size: f64,
    color: Color,
) -> Result<()> {
    ensure!(!text.trim().is_empty(), "Empty ink text");
    let (w, h) = (f64::from(canvas_w), f64::from(canvas_h));
    let size = size.min(h / 2.0).min(w / 2.0);
    let pad_x = (size * 0.76).round().max(12.0);
    let pad_y = (size * 0.43).round().max(8.0);
    let mut block = TextBlock::styled(
        text,
        size,
        canvas_w - 2 * pad_x as i32,
        Weight::MEDIUM,
        1.36,
    )?;
    let width = f64::from(block.width) + 2.0 * pad_x;
    let height = f64::from(block.height) + 2.0 * pad_y;
    let shadow = f64::from(shadow_depth(size as f32));
    let chip_height = height + shadow;
    const MIN_ROOM: f64 = 20.0;
    let fit = |room_w: f64, room_h: f64| 1.0f64.min(room_h / chip_height).min(room_w / width);
    let place_at_text = |px: f64, py: f64, room: f64| {
        let scale = fit(w, room);
        let x = (px.round() - pad_x * scale).min(w - width * scale).max(0.0);
        let y = py.round().min(h - chip_height * scale).max(0.0);
        (x, y, scale)
    };
    let (x, y, scale) = match anchor {
        LabelAnchor::At((x, y)) => {
            // Keep a single label below an adjacent box. Move multiline answers up to fit.
            let room = if block.line_count == 1 {
                h.min((h - y).max(MIN_ROOM))
            } else {
                h
            };
            place_at_text(x, y, room)
        }
        LabelAnchor::Box { rect, half_stroke } => {
            const GAP: f64 = 1.0;
            let x = f64::from(rect.left());
            let above = f64::from(rect.top() - half_stroke).floor();
            let below = h - f64::from(rect.bottom() + half_stroke).ceil();
            let place_above = || place_at_text(x, above - chip_height - GAP, h);
            if above.max(below) < MIN_ROOM {
                let interior = |start: f32, end: f32, limit: f64| {
                    let start = f64::from(start + half_stroke).ceil().max(0.0);
                    let end = f64::from(end - half_stroke).floor().min(limit);
                    if end - start > 2.0 * GAP {
                        (start + GAP, end - GAP)
                    } else {
                        (start, end)
                    }
                };
                let (left, right) = interior(rect.left(), rect.right(), w);
                let (top, bottom) = interior(rect.top(), rect.bottom(), h);
                if right > left && bottom > top {
                    (left, top, fit(right - left, bottom - top))
                } else {
                    place_above()
                }
            } else if above >= chip_height + GAP {
                place_above()
            } else if below > above {
                place_at_text(x, h - below + GAP, h.min(below - GAP))
            } else {
                place_at_text(x, 0.0, above - GAP)
            }
        }
    };

    let bw = width.ceil().max(1.0) as u32;
    let bh = chip_height.ceil().max(1.0) as u32;
    let Some(mut chip) = Pixmap::new(bw, bh) else {
        return Ok(());
    };
    let (fill, _) = color.label_colors();
    draw_background(
        &mut chip,
        Transform::identity(),
        width as f32,
        height as f32,
        size as f32 * 1.04,
        shadow as f32,
        fill,
    );
    block.draw(&mut chip, pad_x as i32, pad_y as i32, color);

    let paint = PixmapPaint {
        opacity: 1.0,
        blend_mode: BlendMode::SourceOver,
        quality: FilterQuality::Bilinear,
    };
    let placed = transform
        .pre_translate(x as f32, y as f32)
        .pre_scale(scale as f32, scale as f32);
    pixmap.draw_pixmap(0, 0, chip.as_ref(), &paint, placed, None);
    Ok(())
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

    fn cards(ink: &Ink) -> &[Card] {
        let [Layer::Cards(cards)] = ink.layers.as_slice() else {
            panic!("expected a card layer")
        };
        cards
    }

    fn outline() -> Value {
        json!({"type":"computer.ink","tool":"pen","color":"cyan","size":6,
            "points":["156,288","464,288","464,436","156,436","156,288"]})
    }

    pub(super) fn pixels(ink: &Ink) -> Result<Vec<u32>> {
        let mut pixmap = Pixmap::new(ink.width as u32, ink.height as u32)
            .context("Failed to allocate test pixmap")?;
        ink.paint(&mut pixmap, ink.width, ink.height)?;
        Ok(pixmap
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[r, g, b, a]| u32::from_be_bytes([a, r, g, b]))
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
            assert!(ink.layers.is_empty());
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
    fn attached_label_leaves_the_top_stroke_intact() -> Result<()> {
        for (width, height, y, box_height, above) in [
            (360, 240, 120, 80, true),
            (360, 240, 40, 80, false),
            (1280, 720, 40, 650, true),
            (1280, 720, 30, 650, false),
            (360, 240, 22, 200, true),
        ] {
            let mut ink = Ink::new(width, height);
            let mut shape =
                json!({"type":"box","drawing_id":"box","origin":[54,y],"size":[200,box_height]});
            ink.apply(&shape)?;
            let plain = pixels(&ink)?;
            shape["label"] = json!("Skydive");
            ink.apply(&shape)?;
            let labeled = pixels(&ink)?;
            assert_ne!(labeled, plain);
            let protected = if above {
                (y - 3) * width as usize..plain.len()
            } else {
                0..(y + box_height + 3) * width as usize
            };
            assert!(
                labeled[protected.clone()] == plain[protected],
                "y={y}, height={box_height}"
            );
        }
        Ok(())
    }

    #[test]
    fn attached_label_stays_inside_a_nearly_full_height_box() -> Result<()> {
        for (width, height) in [(1100, 688), (48, 688), (200, 32)] {
            let mut ink = Ink::new(1280, height as u32 + 32);
            let mut shape =
                json!({"type":"box","drawing_id":"box","origin":[54,16],"size":[width,height]});
            ink.apply(&shape)?;
            let plain = pixels(&ink)?;
            shape["label"] = json!("Skydive");
            ink.apply(&shape)?;
            let labeled = pixels(&ink)?;
            let mut visible = false;
            for (i, (before, after)) in plain.iter().zip(&labeled).enumerate() {
                if before != after {
                    let (x, y) = (i % 1280, i / 1280);
                    assert!(
                        (56..54 + width - 2).contains(&x) && (18..16 + height - 2).contains(&y),
                        "{width}×{height} label outside the box interior at ({x}, {y})"
                    );
                    visible |= x < 128 && y < 64 && after & 0xff > 150;
                }
            }
            assert!(visible, "{width}×{height} missing label text at top left");
        }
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
        assert!(ink.layers.is_empty() && ink.positions.is_empty());
        Ok(())
    }

    #[test]
    fn label_has_rounded_contrast_background_and_fading_shadow() -> Result<()> {
        for color in ["white", "black"] {
            let mut ink = Ink::new(360, 140);
            ink.apply(&json!({"type":"annotations.label","size":28,"x":45,"y":12,"text":"Skydive","color":color}))?;
            let frame = pixels(&ink)?;
            let pixel = |x: usize, y: usize| frame[y * 360 + x];
            assert_eq!(pixel(24, 12), 0);
            let fill = pixel(65, 16);
            if color == "white" {
                assert_eq!(fill, 0xff000000);
            } else {
                assert!(fill & 255 > 230);
            }
            // 39 px line plus 12 px above and below, then a 4 px shadow.
            assert!(pixel(65, 74) >> 24 > 230);
            assert!(pixel(65, 75) > pixel(65, 78));
            assert_ne!(pixel(65, 78), 0);
            assert_eq!(pixel(65, 79), 0);
        }
        Ok(())
    }

    #[test]
    fn pen_above_a_reply_is_visible_and_separates_the_next_reply() -> Result<()> {
        let mut ink = Ink::new(480, 240);
        let reply = |y| json!({"type":"text1","points":[[96,y]],"text":"hello"});
        ink.apply(&reply(40))?;
        ink.apply(&json!({"type":"pen","points":[[110,60],[110,105]],"color":"red","size":10}))?;
        let red = |frame: &[u32], y: usize| (frame[y * 480 + 110] >> 16) & 255;
        assert!(red(&pixels(&ink)?, 60) > 200);
        ink.apply(&reply(82))?;
        let frame = pixels(&ink)?;
        assert!(red(&frame, 60) > 200);
        assert!(red(&frame, 100) < 100);
        Ok(())
    }

    #[test]
    fn settled_pen_and_reply_layers_compact_in_order() -> Result<()> {
        let mut ink = Ink::new(1280, 720);
        let pen = json!({"type":"pen","points":[[110,30],[110,160]],"color":"red","size":10});
        let mut frame = Pixmap::new(1280, 720).unwrap();
        for i in 0..30 {
            ink.apply(&pen)?;
            let y = if i % 2 == 0 { 40 } else { 100 };
            ink.apply(&json!({"type":"text1","points":[[96,y]],"text":"hello"}))?;
            let settled = Instant::now() + std::time::Duration::from_secs(3);
            frame.fill(SkiaColor::TRANSPARENT);
            assert!(!ink.paint_animated(&mut frame, 1280, 720, settled)?);
            assert!(
                ink.layers.len() <= 2,
                "pair {i}: {} layers",
                ink.layers.len()
            );
            assert!(frame.pixel(110, y + 20).unwrap().red() < 100);
            if i > 0 {
                assert!(frame.pixel(110, 160 - y).unwrap().red() > 200);
            }
        }
        for (x, y) in [(110, 32), (130, 60)] {
            ink.apply(&json!({"type":"eraser","points":[[x,y]]}))?;
            assert_eq!(pixels(&ink)?[y * 1280 + x], 0);
        }
        let wipe = json!({"type":"eraser","size":500,"points":[[160,100]]});
        ink.apply(&wipe)?;
        assert!(ink.layers.is_empty());
        ink.apply(&wipe)?;
        assert!(ink.layers.is_empty());
        Ok(())
    }

    #[test]
    fn settled_partial_erasures_bound_retained_pixmaps() -> Result<()> {
        let mut ink = Ink::new(480, 240);
        let reply = json!({"type":"text1","points":[[96,40]],"text":"first line\nsecond line"});
        let erase = json!({"type":"eraser","points":[[110,60]],"size":20});
        let mut frame = ink.surface()?;
        for i in 0..30 {
            ink.apply(&reply)?;
            ink.apply(&erase)?;
            let mut expected = ink.surface()?;
            ink.paint(&mut expected, 480, 240)?;
            frame.fill(SkiaColor::TRANSPARENT);
            let settled = Instant::now() + std::time::Duration::from_secs(3);
            assert!(!ink.paint_animated(&mut frame, 480, 240, settled)?);
            assert!(frame.data() == expected.data(), "pair {i}");
            assert!(
                matches!(ink.layers.as_slice(), [Layer::Raster(_)]),
                "pair {i}"
            );
        }
        assert_eq!(frame.pixel(110, 60).unwrap().alpha(), 0);
        assert_eq!(frame.pixel(130, 100).unwrap().alpha(), 255);
        ink.apply(&json!({"type":"eraser","points":[[110,60]],"size":4}))?;
        let before = pixels(&ink)?;
        ink.apply(&json!({"type":"eraser","points":[[130,100]],"size":4}))?;
        assert_ne!(before, pixels(&ink)?);
        assert_eq!(pixels(&ink)?[100 * 480 + 130], 0);
        Ok(())
    }

    #[test]
    fn only_consecutive_stacked_replies_share_a_card() -> Result<()> {
        let reply = |x, y| json!({"type":"text1","points":[[x,y]],"text":"hello"});
        for (middle, last, expected) in [
            (reply(96, 40), None, 2),
            (reply(380, 60), Some(reply(96, 80)), 3),
            (reply(96, 80), Some(reply(96, 80)), 2),
            (
                json!({"type":"annotations.label","text":"note","x":280,"y":50}),
                Some(reply(96, 80)),
                2,
            ),
        ] {
            let mut ink = Ink::new(480, 240);
            ink.apply(&reply(96, 40))?;
            ink.apply(&middle)?;
            if let Some(last) = last {
                ink.apply(&last)?;
            }
            assert_eq!(cards(&ink).len(), expected, "{middle}");
        }
        Ok(())
    }

    #[test]
    fn dark_replies_use_light_backgrounds_and_dark_dots() -> Result<()> {
        for color in ["black", "#000000"] {
            let mut ink = Ink::new(360, 140);
            ink.apply(&json!({"type":"text1","size":28,"points":[[45,12]],"text":"Skydive","color":color}))?;
            let frame = pixels(&ink)?;
            assert!(frame[16 * 360 + 65] & 255 > 230, "{color}");
            assert!(
                frame
                    .chunks(360)
                    .skip(30)
                    .take(25)
                    .any(|row| row[50..110].iter().any(|p| p & 255 < 80 && p >> 24 > 230))
            );
            let mut image = Pixmap::new(360, 140).unwrap();
            ink.paint_animated(
                &mut image,
                360,
                140,
                cards(&ink)[0].live().unwrap().reveal_start(),
            )?;
            assert!(image.pixel(57, 43).unwrap().blue() < 40);
            assert!(image.pixel(57, 43).unwrap().alpha() > 240);
        }
        Ok(())
    }

    #[test]
    fn animated_text_reveals_stable_glyphs_then_settles() -> Result<()> {
        use std::time::Duration;
        let mut ink = Ink::new(960, 320);
        ink.apply(&json!({"type":"computer.ink","tool":"text1","color":"cyan","size":28,"points":[[96,40]],"text":"abcdefghijklm\nABCDEFGHIJKLM"}))?;
        let start = cards(&ink)[0].live().unwrap().reveal_start() - Duration::from_millis(133);
        let mut render = |ms| -> Result<Pixmap> {
            let now = start + Duration::from_millis(ms);
            let mut image = Pixmap::new(960, 320).unwrap();
            let running = ink.paint_animated(&mut image, 960, 320, now)?;
            assert_eq!(running, ms < 466);
            assert_eq!(running, ink.is_animating(now));
            Ok(image)
        };
        let dot = |image: &Pixmap| {
            let mut count = 0;
            let (mut x, mut y) = (0, 0);
            for (i, p) in image.pixels().iter().enumerate() {
                if p.red() > 235 {
                    count += 1;
                    x += i % 960;
                    y += i / 960;
                }
            }
            (count, x / count.max(1), y / count.max(1))
        };
        assert!(render(0)?.data().iter().all(|&b| b == 0));
        let entering = dot(&render(66)?);
        let mid = render(183)?;
        let riding = dot(&mid);
        assert!(entering.0 > 0 && entering.0 < riding.0 && entering.1 < riding.1);
        assert!(mid.pixel(145, 96).unwrap().alpha() == 0);
        let next = render(243)?;
        assert_eq!(next.pixel(145, 96).unwrap().alpha(), 255);
        assert!(dot(&next).1 < riding.1 && dot(&next).2 > riding.2);
        let full = dot(&render(333)?);
        let exiting = dot(&render(399)?);
        assert!(exiting.0 < full.0 && exiting.1 > full.1);
        let settled = render(466)?;
        assert_eq!(dot(&settled).0, 0);
        let mut plain = Pixmap::new(960, 320).unwrap();
        ink.paint(&mut plain, 960, 320)?;
        assert!(plain.data() == settled.data());
        let mut revealed = 0;
        for (before, after) in mid.pixels().iter().zip(settled.pixels()) {
            if before.green() > 100 && before.red() < 70 {
                assert_eq!(before, after);
                revealed += 1;
            }
        }
        assert!(revealed > 0);
        Ok(())
    }

    #[test]
    fn wider_reply_at_the_same_anchor_covers_old_glyphs() -> Result<()> {
        let reply =
            |text| json!({"type":"text1","size":28,"color":"cyan","points":[[96,40]],"text":text});
        let mut ink = Ink::new(480, 240);
        ink.apply(&reply("OLD"))?;
        ink.apply(&reply("NEW VALUE"))?;
        let mut single = Ink::new(480, 240);
        single.apply(&reply("NEW VALUE"))?;
        for (old, new) in pixels(&ink)?.iter().zip(pixels(&single)?) {
            if new >> 24 == 255 {
                assert_eq!(*old, new);
            }
        }
        Ok(())
    }

    #[test]
    fn separate_card_backgrounds_never_cover_glyphs() -> Result<()> {
        let mut ink = Ink::new(960, 320);
        ink.apply(&json!({"type":"computer.ink","tool":"text1","size":28,"color":"cyan","points":[[96,40]],"text":"другу ряд"}))?;
        let before = pixels(&ink)?;
        ink.apply(&json!({"type":"computer.ink","tool":"text1","size":28,"color":"orange","points":[[96,66]],"text":"другу ряд"}))?;
        assert_eq!(cards(&ink).len(), 2);
        let after = pixels(&ink)?;
        let settled = Instant::now() + std::time::Duration::from_secs(3);
        assert!(!ink.paint_animated(&mut ink.surface()?, 960, 320, settled)?);
        assert!(
            matches!(ink.layers.as_slice(), [Layer::Raster(_), Layer::Cards(tail)] if tail.len() == 1)
        );
        assert!(pixels(&ink)? == after);
        for (a, b) in before.iter().zip(after) {
            if a & 255 > 100 {
                assert_eq!(*a, b);
            }
        }
        Ok(())
    }

    #[test]
    fn desktop_reply_at_1080p_uses_native_glyphs_and_a_compact_pill() -> Result<()> {
        let coverage = |image: &Pixmap| {
            image
                .pixels()
                .iter()
                .map(|p| p.blue())
                .filter(|&b| b > 0)
                .collect::<Vec<_>>()
        };
        for (size, font_px) in [(None, 26.0), (Some(28), 28.0)] {
            let mut ink = Ink::new(1280, 720);
            let mut reply = json!({"type":"text1","points":[[96,40]],"text":"H"});
            if let Some(size) = size {
                reply["size"] = json!(size);
            }
            ink.apply(&reply)?;
            let mut frame = Pixmap::new(1920, 1080).unwrap();
            ink.paint(&mut frame, 1920, 1080)?;
            let height = frame
                .pixels()
                .as_chunks::<1920>()
                .0
                .iter()
                .filter(|row| row.iter().any(|p| p.alpha() == 255))
                .count();
            assert!((58..=66).contains(&height), "pill height {height}");

            let mut reference = Pixmap::new(64, 64).unwrap();
            TextBlock::styled("H", font_px, 64, Weight::MEDIUM, 1.36)?.draw(
                &mut reference,
                0,
                0,
                Color::parse("primary"),
            );
            let expected = coverage(&reference);
            assert!(!expected.is_empty() && coverage(&frame) == expected);
        }
        Ok(())
    }

    #[test]
    fn desktop_card_wraps_and_finishes_long_text_on_time() -> Result<()> {
        use std::time::Duration;
        let mut ink = Ink::new(1280, 720);
        ink.apply(&json!({"type":"computer.ink","tool":"text1","points":[[32,32]],"text":"a very long message ".repeat(24)}))?;
        let start = cards(&ink)[0].live().unwrap().reveal_start();
        assert!(ink.is_animating(start));
        assert!(!ink.is_animating(start + Duration::from_millis(2368)));
        let mut image = Pixmap::new(1920, 1080).unwrap();
        ink.paint(&mut image, 1920, 1080)?;
        let width = image
            .pixels()
            .as_chunks::<1920>()
            .0
            .iter()
            .filter_map(|row| row.iter().rposition(|p| p.blue() > 0))
            .max()
            .unwrap()
            + 1
            - 48;
        assert!((720..=807).contains(&width), "text width {width}");
        assert!(image.pixels()[300 * 1920..].iter().any(|p| p.blue() > 0));
        ink.apply(&json!({"type":"annotations.clear"}))?;
        assert!(!ink.is_animating(start));
        Ok(())
    }

    #[test]
    fn stacked_replies_match_one_card_down_to_the_descenders() -> Result<()> {
        let reply = |y, text: &str| json!({"type":"computer.ink","tool":"text1","color":"cyan","size":28,"points":[[96,y]],"text":text});
        let compare = |lines: &[(i32, &str)]| -> Result<Ink> {
            let mut stacked = Ink::new(960, 320);
            for &(y, text) in lines {
                stacked.apply(&reply(y, text))?;
            }
            assert_eq!(cards(&stacked).len(), 1, "{lines:?}");
            let mut multiline = Ink::new(960, 320);
            let text = lines
                .iter()
                .map(|(_, text)| *text)
                .collect::<Vec<_>>()
                .join("\n");
            multiline.apply(&reply(40, &text))?;
            assert!(pixels(&stacked)? == pixels(&multiline)?, "{lines:?}");
            Ok(stacked)
        };
        compare(&[
            (40, "first"),
            (66, "second"),
            (92, "third"),
            (118, "fourth"),
        ])?;
        let wrapped = "A desktop reply long enough to wrap onto another line of text.";
        assert_eq!(
            TextBlock::styled(
                wrapped,
                28.0 * 2.0 / 3.0,
                (960.0 * 0.42) as i32,
                Weight::MEDIUM,
                1.36
            )?
            .line_count,
            2
        );
        compare(&[(40, wrapped), (78, "next")])?;
        let line = "другу ряд";
        let mut stacked = compare(&[(40, line), (78, line), (120, line)])?;
        let frame = pixels(&stacked)?;
        for row in 0..26 {
            let start = (49 + row) * 960;
            for offset in [26, 52] {
                let other = start + offset * 960;
                assert!(
                    frame[start..start + 960]
                        .iter()
                        .zip(&frame[other..other + 960])
                        .all(|(a, b)| a & 255 == b & 255)
                );
            }
        }
        let start = cards(&stacked)[0].live().unwrap().reveal_start();
        stacked
            .apply(&json!({"type":"computer.ink","tool":"eraser","size":16,"points":[[120,80]]}))?;
        let erased = pixels(&stacked)?;
        assert!(!stacked.is_animating(start));
        assert_eq!(erased[80 * 960 + 120], 0);
        assert!(erased[90 * 960..] == frame[90 * 960..]);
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
