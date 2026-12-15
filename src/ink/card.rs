use std::time::Duration;

use cosmic_text::LayoutGlyph;

use super::*;

const DOT_TIME: Duration = Duration::from_millis(133);
const MAX_REVEAL: Duration = Duration::from_millis(2500).saturating_sub(DOT_TIME.saturating_mul(2));
const CHARS_PER_SECOND: f64 = 130.0;
const DESKTOP_WIDTH: i32 = 900;

struct Line {
    start: Instant,
    end: Instant,
    clusters: Vec<usize>,
    glyphs: Vec<LayoutGlyph>,
    baseline: f32,
    width: f32,
}

struct Frame {
    width: f32,
    height: f32,
    lines: usize,
    last_glyphs: usize,
    dot: Option<(f32, f32, f32)>,
}

pub(super) enum Card {
    Live(Reply),
    Baked {
        bounds: Rect,
        pixels: Pixmap,
        text_bottom: f32,
    },
}

impl Card {
    pub(super) fn live(&self) -> Option<&Reply> {
        match self {
            Self::Live(reply) => Some(reply),
            Self::Baked { .. } => None,
        }
    }

    pub(super) fn empty(&self) -> bool {
        matches!(self, Self::Baked { pixels, .. } if empty(pixels))
    }

    fn bounds(&self) -> Rect {
        match self {
            Self::Live(reply) => reply.bounds(),
            Self::Baked { bounds, .. } => *bounds,
        }
    }

    fn text_bottom(&self) -> f32 {
        match self {
            Self::Live(reply) => reply.text_bottom(),
            Self::Baked { text_bottom, .. } => *text_bottom,
        }
    }

    pub(super) fn erase(&mut self, points: &[Point], eraser: &Eraser) -> Result<()> {
        let bounds = self.bounds();
        let radius = eraser.stroke.width / 2.0;
        let target = bounds
            .outset(radius, radius)
            .context("Invalid eraser bounds")?;
        if !intersects(points, target) {
            return Ok(());
        }
        let offset = Transform::from_translate(-bounds.left(), -bounds.top());
        match self {
            Self::Live(reply) => {
                let mut pixels = Pixmap::new(bounds.width() as u32, bounds.height() as u32)
                    .context("Failed to allocate erased card")?;
                let frame = reply.frame(None);
                reply.draw_background(&mut pixels, offset, &frame);
                reply.draw_text(&mut pixels, offset, &frame)?;
                if !eraser.erase_card(&mut pixels, offset) {
                    return Ok(());
                }
                *self = Self::Baked {
                    bounds,
                    pixels,
                    text_bottom: reply.text_bottom(),
                };
            }
            Self::Baked { pixels, .. } => eraser.apply(pixels, offset),
        }
        Ok(())
    }
}

fn intersects(points: &[Point], rect: Rect) -> bool {
    let segment = |(x, y): Point, (u, v): Point| {
        let (mut enter, mut exit) = (0.0_f64, 1.0_f64);
        for (start, delta, low, high) in [
            (x, u - x, rect.left(), rect.right()),
            (y, v - y, rect.top(), rect.bottom()),
        ] {
            let (lo, hi) = (f64::from(low) - start, f64::from(high) - start);
            if delta == 0.0 {
                if lo > 0.0 || hi < 0.0 {
                    return false;
                }
            } else {
                let (a, b) = (lo / delta, hi / delta);
                enter = enter.max(a.min(b));
                exit = exit.min(a.max(b));
            }
        }
        enter <= exit
    };
    match points {
        [point] => segment(*point, *point),
        _ => points.windows(2).any(|p| segment(p[0], p[1])),
    }
}

pub(super) struct Reply {
    anchor: Point,
    last_input_y: f64,
    size: f32,
    pad_y: f32,
    color: Color,
    lines: Vec<Line>,
    width: f32,
    placement: Transform,
    above: Vec<Rect>,
}

impl Reply {
    fn pad_x(&self) -> f32 {
        (self.size * 0.76).round()
    }

    fn line_height(&self) -> f32 {
        (self.size * 1.36).ceil().max(self.size + 1.0)
    }

    fn height(&self, count: usize) -> f32 {
        self.line_height() * count as f32 + 2.0 * self.pad_y
    }

    fn place(&mut self, w: f32, h: f32) {
        let width = self.width + 2.0 * self.pad_x();
        let height = self.height(self.lines.len()) + shadow_depth(self.size);
        let room = if self.lines.len() == 1 {
            (h - self.anchor.1 as f32).max(20.0).min(h)
        } else {
            h
        };
        let scale = 1.0_f32.min(room / height).min(w / width);
        let x = (self.anchor.0.round() as f32 - self.pad_x() * scale)
            .min(w - width * scale)
            .max(0.0);
        let y = (self.anchor.1.round() as f32)
            .min(h - height * scale)
            .max(0.0);
        self.placement = Transform::from_translate(x, y).pre_scale(scale, scale);
    }

    fn bounds(&self) -> Rect {
        let bottom = self.placement.ty
            + (self.height(self.lines.len()) + shadow_depth(self.size)) * self.placement.sy;
        Rect::from_ltrb(
            self.placement.tx.floor(),
            self.placement.ty.floor(),
            self.right().ceil(),
            bottom.ceil(),
        )
        .unwrap()
    }

    fn text_bottom(&self) -> f32 {
        // Last pixel row of the line box, excluding bottom padding.
        self.placement.ty + (self.height(self.lines.len()) - self.pad_y) * self.placement.sy - 1.0
    }

    fn grazes(&self, bottom: f32) -> bool {
        let y = self.placement.ty;
        y < bottom && y + self.pad_y * self.placement.sy >= bottom
    }

    fn accepts(&self, other: &Self) -> bool {
        let bottom = self.placement.ty + self.height(self.lines.len()) * self.placement.sy;
        let next = self.last_input_y + 1.8 * f64::from(self.line_height());
        self.color == other.color
            && (self.size - other.size).abs() <= self.size * 0.25
            && other.anchor.1 > self.last_input_y
            && other.anchor.1 <= f64::from(bottom).max(next)
            && self.placement.tx < other.right()
            && other.placement.tx < self.right()
    }

    fn right(&self) -> f32 {
        self.placement.tx + (self.width + 2.0 * self.pad_x()) * self.placement.sx
    }

    fn shape(&mut self, text: &str, w: i32, h: i32) -> Result<()> {
        let available = w - 2 * self.pad_x() as i32;
        let wrap = if w >= DESKTOP_WIDTH {
            available.min((w as f32 * 0.42) as i32)
        } else {
            available
        };
        let block = TextBlock::styled(text, self.size.into(), wrap, Weight::MEDIUM, 1.36)?;
        let start = Instant::now() + DOT_TIME;
        self.width = self.width.max(block.width as f32);
        for run in block.buffer.layout_runs() {
            let mut glyphs = run.glyphs.to_vec();
            // Right-aligned runs are positioned relative to the wrap limit.
            let left = glyphs
                .iter()
                .map(|g| g.x)
                .reduce(f32::min)
                .unwrap_or_default();
            for glyph in &mut glyphs {
                glyph.x -= left;
            }
            let mut count = 0;
            let clusters = glyphs
                .chunk_by(|a, b| a.start == b.start)
                .map(|cluster| {
                    count += cluster.len();
                    count
                })
                .collect();
            let width = glyphs.iter().map(|g| g.x + g.w).fold(run.line_w, f32::max);
            self.lines.push(Line {
                start,
                end: start,
                clusters,
                glyphs,
                baseline: run.line_y - run.line_top,
                width,
            });
        }
        self.place(w as f32, h as f32);
        Ok(())
    }

    pub(super) fn reveal_start(&self) -> Instant {
        self.lines[0].start
    }

    fn schedule(&mut self, from: usize, now: Instant) {
        // Retiming queued lines keeps a burst bounded without moving any already visible glyph.
        let from = self.lines[..from].partition_point(|line| line.start <= now);
        let mut start = if from == 0 {
            self.lines[0].start
        } else {
            self.lines[from - 1].end.max(now)
        };
        let pending = &mut self.lines[from..];
        let count: usize = pending.iter().map(|line| line.clusters.len().max(1)).sum();
        let budget = (now + MAX_REVEAL + DOT_TIME)
            .saturating_duration_since(start)
            .min(MAX_REVEAL);
        let rate = CHARS_PER_SECOND.max(count as f64 / budget.as_secs_f64());
        for line in pending {
            line.start = start;
            start += Duration::from_secs_f64(line.clusters.len().max(1) as f64 / rate);
            line.end = start;
        }
    }

    pub(super) fn animating(&self, now: Instant) -> bool {
        now < self.lines.last().unwrap().end + DOT_TIME
    }

    fn frame(&self, now: Option<Instant>) -> Frame {
        let pad = self.pad_x();
        let settled = self.width + 2.0 * pad;
        let Some(now) = now.filter(|&t| self.animating(t)) else {
            return Frame {
                width: settled,
                height: self.height(self.lines.len()),
                lines: self.lines.len(),
                last_glyphs: self.lines.last().unwrap().glyphs.len(),
                dot: None,
            };
        };
        let smooth = |t: f32| t * t * (3.0 - 2.0 * t);
        let radius = 0.44 * self.size;
        let first = self.reveal_start();
        if now < first {
            let t = smooth(1.0 - ((first - now).as_secs_f32() / DOT_TIME.as_secs_f32()).min(1.0));
            let diameter = self.height(1).min(settled);
            return Frame {
                width: diameter * t,
                height: diameter * t,
                lines: 0,
                last_glyphs: 0,
                dot: Some((diameter / 2.0, self.height(1) / 2.0, radius * t)),
            };
        }
        let index = self.lines.partition_point(|line| line.start <= now) - 1;
        let line = &self.lines[index];
        let t = ((now - line.start).as_secs_f32() / (line.end - line.start).as_secs_f32()).min(1.0);
        let progress = 0.68 * t + 0.32 * t * t;
        let count = (progress * line.clusters.len() as f32) as usize;
        let last_glyphs = if count == 0 {
            0
        } else {
            line.clusters[count - 1]
        };
        const GAP: f32 = 5.0;
        let previous = self.lines[..index]
            .iter()
            .map(|l| l.width + GAP)
            .fold(0.0, f32::max);
        let advance = line.glyphs[..last_glyphs]
            .iter()
            .map(|g| g.x + g.w)
            .fold(0.0, f32::max);
        let exit = smooth(
            (now.saturating_duration_since(line.end).as_secs_f32() / DOT_TIME.as_secs_f32())
                .min(1.0),
        );
        let gap = if last_glyphs == 0 { 0.0 } else { GAP };
        let width = previous.max(advance + gap) + 2.0 * radius;
        let width = (width.ceil() + 2.0 * pad).min(settled);
        let dot_radius = radius * (1.0 - exit);
        let dot_x = (pad + advance + gap + radius + 0.8 * self.size * exit).min(width - dot_radius);
        let dot_y = self.pad_y + (index as f32 + 0.5) * self.line_height();
        Frame {
            width,
            height: self.height(index + 1),
            lines: index + 1,
            last_glyphs,
            dot: Some((dot_x, dot_y, dot_radius)),
        }
    }

    fn draw_background(&self, pixmap: &mut Pixmap, transform: Transform, frame: &Frame) {
        let mut placed = transform.pre_concat(self.placement);
        if frame.lines == 0 {
            let x = (self.height(1).min(self.width + 2.0 * self.pad_x()) - frame.width) / 2.0;
            let y = (self.height(1) - frame.height) / 2.0;
            placed = placed.pre_translate(x, y);
        }
        if frame.height > 0.0 {
            // Preserve the neighbour under just the grazing padding, even after it was flattened.
            let strips: Vec<_> = self
                .above
                .iter()
                .filter(|above| self.grazes(above.bottom()))
                .filter_map(|above| {
                    let rect = above
                        .intersect(&self.bounds())?
                        .transform(transform)?
                        .round_out()?;
                    Some((rect, pixmap.clone_rect(rect)?))
                })
                .collect();
            draw_background(
                pixmap,
                placed,
                frame.width,
                frame.height,
                if frame.lines == 0 {
                    frame.height / 2.0
                } else {
                    self.size * 1.04
                },
                shadow_depth(self.size),
                self.color.label_colors().0,
            );
            for (rect, saved) in strips {
                pixmap.draw_pixmap(
                    rect.left(),
                    rect.top(),
                    saved.as_ref(),
                    &PixmapPaint {
                        blend_mode: BlendMode::Source,
                        ..Default::default()
                    },
                    Transform::identity(),
                    None,
                );
            }
        }
    }

    fn draw_text(&self, pixmap: &mut Pixmap, transform: Transform, frame: &Frame) -> Result<()> {
        if frame.lines == 0 || (frame.lines == 1 && frame.last_glyphs == 0) {
            return Ok(());
        }
        // Swash takes one scale. Only non-uniform outputs need a stretched bitmap.
        let placed = transform.pre_concat(self.placement);
        let (scale, offset, dx, dy) = if placed.sx == placed.sy {
            (
                placed.sx,
                Transform::from_translate(placed.tx.floor(), placed.ty.floor()),
                placed.tx.fract(),
                placed.ty.fract(),
            )
        } else {
            (
                self.placement.sx,
                transform.pre_translate(self.placement.tx, self.placement.ty),
                0.0,
                0.0,
            )
        };
        let w = (frame.width * scale + dx).ceil() as u32;
        let h = (frame.height * scale + dy).ceil() as u32;
        let mut layer = Pixmap::new(w, h).context("Failed to allocate card text")?;
        let mut engine = text_engine().lock().unwrap();
        let TextEngine {
            font_system,
            swash_cache,
        } = &mut *engine;
        for (index, line) in self.lines[..frame.lines].iter().enumerate() {
            let y = self.pad_y + index as f32 * self.line_height() + line.baseline;
            let glyphs = if index + 1 == frame.lines {
                &line.glyphs[..frame.last_glyphs]
            } else {
                &line.glyphs
            };
            for glyph in glyphs {
                let physical = glyph.physical((self.pad_x() * scale + dx, y * scale + dy), scale);
                swash_cache.with_pixels(
                    font_system,
                    physical.cache_key,
                    self.color.to_text_color(),
                    |x, y, c| {
                        let (r, g, b, a) = c.as_rgba_tuple();
                        blend_pixel(&mut layer, x + physical.x, y + physical.y, r, g, b, a);
                    },
                );
            }
        }
        drop(engine);
        draw_raster(pixmap, &layer, offset);
        Ok(())
    }
}

impl Ink {
    pub(super) fn add_card(
        &mut self,
        anchor: Point,
        size: f64,
        color: Color,
        text: &str,
    ) -> Result<()> {
        ensure!(!text.trim().is_empty(), "Empty ink text");
        // Desktop ink uses 720p coordinates for a 1080p reference display.
        let (size, padding) = if self.width >= DESKTOP_WIDTH {
            (size * (2.0 / 3.0), 0.5)
        } else {
            (size, 0.43)
        };
        let size = (size as f32).min(self.width.min(self.height) as f32 / 2.0);
        let mut new = Reply {
            anchor,
            last_input_y: anchor.1,
            size,
            pad_y: (size * padding).round(),
            color,
            lines: vec![],
            width: 0.0,
            placement: Transform::identity(),
            above: Vec::new(),
        };
        new.shape(text, self.width, self.height)?;
        if self.can_stack
            && let Some(Layer::Cards(cards)) = self.layers.last_mut()
            && let Some(Card::Live(card)) = cards.last_mut()
            && card.accepts(&new)
        {
            let from = card.lines.len();
            if card.size != size {
                card.shape(text, self.width, self.height)?;
            } else {
                card.width = card.width.max(new.width);
                card.lines.append(&mut new.lines);
                card.place(self.width as f32, self.height as f32);
            }
            card.last_input_y = anchor.1;
            card.schedule(from, Instant::now());
        } else {
            new.schedule(0, Instant::now());
            if let Some(Layer::Cards(cards)) = self.layers.last_mut() {
                for card in cards.iter() {
                    let bottom = card.text_bottom();
                    if new.grazes(bottom) {
                        let bounds = card.bounds();
                        if new.placement.tx < bounds.right()
                            && bounds.left() < new.right()
                            && let Some(area) =
                                Rect::from_ltrb(bounds.left(), bounds.top(), bounds.right(), bottom)
                            && !new.above.contains(&area)
                        {
                            new.above.push(area);
                        }
                    }
                }
                cards.push(Card::Live(new));
            } else {
                self.layers.push(Layer::Cards(vec![Card::Live(new)]));
            }
        }
        Ok(())
    }
}

pub(super) fn draw_cards(
    cards: &[Card],
    pixmap: &mut Pixmap,
    transform: Transform,
    now: Option<Instant>,
) -> Result<()> {
    for card in cards {
        match card {
            Card::Live(reply) => {
                let frame = reply.frame(now);
                reply.draw_background(pixmap, transform, &frame);
                reply.draw_text(pixmap, transform, &frame)?;
                if let Some((x, y, r)) = frame.dot
                    && r > 0.0
                    && let Some(dot) = PathBuilder::from_circle(x, y, r)
                {
                    pixmap.fill_path(
                        &dot,
                        &reply.color.label_colors().1.paint(),
                        FillRule::Winding,
                        transform.pre_concat(reply.placement),
                        None,
                    );
                }
            }
            Card::Baked { bounds, pixels, .. } => draw_raster(
                pixmap,
                pixels,
                transform.pre_translate(bounds.left(), bounds.top()),
            ),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn erasing_one_card_preserves_the_other_during_and_after_reveal() -> Result<()> {
        use crate::ink::tests::pixels;
        let mut ink = Ink::new(480, 240);
        for x in [60, 310] {
            ink.apply(&json!({"type":"text1","points":[[x,40]],"text":"hello"}))?;
        }
        // Erasing compacts at wall time, even when painting at a fixed animation time.
        let start = Instant::now() + Duration::from_secs(60);
        let [Layer::Cards(cards)] = ink.layers.as_mut_slice() else {
            panic!("expected two live cards")
        };
        for card in cards {
            let Card::Live(reply) = card else {
                panic!("expected a live card")
            };
            let line = &mut reply.lines[0];
            line.end = start + (line.end - line.start);
            line.start = start;
        }
        let animated = |ink: &mut Ink| -> Result<Pixmap> {
            let mut frame = Pixmap::new(480, 240).unwrap();
            assert!(ink.paint_animated(&mut frame, 480, 240, start)?);
            Ok(frame)
        };
        let before = animated(&mut ink)?;
        let settled = pixels(&ink)?;
        ink.apply(&json!({"type":"eraser","points":[[20,15],[450,15],[450,220]]}))?;
        assert!(animated(&mut ink)?.data() == before.data());
        assert!(pixels(&ink)? == settled);
        ink.apply(&json!({"type":"eraser","points":[[220,70]]}))?;
        assert!(animated(&mut ink)?.data() == before.data());
        ink.apply(&json!({"type":"eraser","size":20,"points":[[80,20],[80,68]]}))?;
        let partial = pixels(&ink)?;
        ink.apply(&json!({"type":"eraser","size":4,"points":[[80,54]]}))?;
        assert!(partial == pixels(&ink)?);
        let after = animated(&mut ink)?;
        let erased = pixels(&ink)?;
        assert_eq!(erased[66 * 480 + 80], 0);
        for y in 0..240 {
            let right = y * 480 + 240..(y + 1) * 480;
            assert_eq!(
                &after.pixels()[right.clone()],
                &before.pixels()[right.clone()]
            );
            assert_eq!(&erased[right.clone()], &settled[right]);
        }
        let wipe = json!({"type":"eraser","size":200,"points":[[100,70]]});
        ink.apply(&wipe)?;
        assert!(matches!(ink.layers.as_slice(), [Layer::Cards(cards)] if cards.len() == 1));
        let wiped = pixels(&ink)?;
        ink.apply(&wipe)?;
        assert!(wiped == pixels(&ink)?);
        assert!(ink.is_animating(start));
        Ok(())
    }

    #[test]
    fn wrapped_pill_never_shrinks_or_clips_the_exit_dot() -> Result<()> {
        let mut ink = Ink::new(340, 320);
        ink.apply(&json!({"type":"text1","points":[[339,24]],"text":"A wrapped reply runs onto a second line and ends here."}))?;
        let [Layer::Cards(cards)] = ink.layers.as_slice() else {
            panic!()
        };
        let card = cards[0].live().unwrap();
        assert!(card.lines.len() > 1);
        let settled = card.frame(None).width;
        let mut now = card.reveal_start();
        let mut previous = 0.0;
        while card.animating(now) {
            let frame = card.frame(Some(now));
            assert!((previous..=settled).contains(&frame.width));
            previous = frame.width;
            let (x, _, radius) = frame.dot.unwrap();
            assert!(radius >= 0.0 && x + radius <= frame.width + 0.001);
            assert!(card.placement.tx + (x + radius) * card.placement.sx <= 340.001);
            now += Duration::from_millis(1);
        }
        assert_eq!(previous, settled);
        Ok(())
    }

    #[test]
    fn appended_line_starts_at_previous_end_or_immediately_when_settled() -> Result<()> {
        let mut ink = Ink::new(960, 320);
        for (x, y, size) in [(96, 40, 28), (118, 80, 26)] {
            ink.apply(&json!({"type":"computer.ink","tool":"text1","points":[[x,y]],"size":size,"text":"abcdefghijklm"}))?;
        }
        let [Layer::Cards(cards)] = ink.layers.as_mut_slice() else {
            panic!("expected cards")
        };
        let [Card::Live(card)] = cards.as_mut_slice() else {
            panic!("expected one card")
        };
        let start = card.reveal_start();
        let end = card.lines[0].end;
        assert!(card.lines[1].end > card.lines[1].start && card.lines[1].start >= end);
        let mid = start + (end - start) / 2;
        card.schedule(1, mid);
        let before = card.frame(Some(mid));
        assert_eq!(before.lines, 1);
        assert!(before.last_glyphs > 0 && before.last_glyphs < 13);
        assert_eq!(card.lines[1].start, end);
        let next = card.frame(Some(end));
        assert_eq!((next.lines, next.last_glyphs), (2, 0));
        assert!(next.dot.unwrap().1 > before.dot.unwrap().1);

        let later = end + Duration::from_secs(2);
        card.schedule(1, later);
        let paused = card.frame(Some(later - DOT_TIME));
        assert_eq!(paused.dot.unwrap().2, 0.0);
        assert_eq!(card.lines[0].end, end);
        assert_eq!(card.lines[1].start, later);
        let resumed = card.frame(Some(later));
        assert_eq!(resumed.lines, 2);
        assert_eq!(resumed.dot, next.dot);
        Ok(())
    }
}
