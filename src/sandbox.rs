//! The sandbox never reads a physical display or injects input.
use anyhow::{Context as _, Result, bail};
use cairo::{Context, Format, ImageSurface};
use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};
use pangocairo::functions::show_layout;
use serde_json::Value;

use crate::{
    cursor::Cursor,
    ink::{Ink, is_drawing, layout},
    protocol::Screen,
};

pub const SCREEN: Screen = Screen {
    width: 1280,
    height: 720,
    ink: true,
};

pub struct Sandbox {
    demo: bool,
    cursor: Cursor,
    typed: String,
    frame: u64,
    step: u8,
    pub ink: Ink,
}

impl Sandbox {
    pub fn new(demo: bool) -> Self {
        Self {
            demo,
            cursor: Cursor { x: 640, y: 100 },
            typed: String::new(),
            frame: 0,
            step: 1,
            ink: Ink::new(SCREEN.width, SCREEN.height),
        }
    }

    pub fn execute(&mut self, command: &Value) -> Result<u8> {
        let kind = command["type"].as_str().context("Missing command type")?;
        match kind {
            _ if is_drawing(kind) => self.ink.apply(command)?,
            "computer.move" | "computer.click" => {
                self.cursor = self.cursor.target(command, SCREEN)?;
                if kind == "computer.click" {
                    let Cursor { x, y } = self.cursor;
                    println!("[SANDBOX] click at ({x}, {y})");
                    self.step = match (self.step, x, y) {
                        (step, 160..=460, 290..=430) if !self.demo || step == 1 => 2,
                        (step, 800..=1120, 410..=550) if !self.demo || step == 2 => 3,
                        _ => self.step,
                    };
                }
            }
            "computer.text" => self
                .typed
                .push_str(command["text"].as_str().context("Missing text")?),
            "computer.press" => {
                if let Some(ch) = command["character"]
                    .as_str()
                    .or_else(|| command["key"].as_str())
                    && ch.chars().count() == 1
                {
                    self.typed.push_str(ch);
                }
            }
            "computer.stop" | "computer.hangup" | "computer.release" | "computer.wait"
            | "computer.sleep" => {}
            _ => bail!("Unsupported sandbox command: {kind}"),
        }
        Ok(self.step)
    }

    pub fn frame(&mut self) -> Result<Vec<u8>> {
        let (width, height) = (SCREEN.width as i32, SCREEN.height as i32);
        let image = ImageSurface::create(Format::Rgb24, width, height)?;
        let cr = Context::new(&image)?;
        self.frame += 1;
        let text = |x: f64, y: f64, size: f64, s: &str| -> Result<()> {
            let line = layout(&cr, s, size, width - x as i32 - 15)?;
            cr.move_to(x, y);
            cr.set_source_rgb(0.96, 0.97, 1.0);
            show_layout(&cr, &line);
            Ok(())
        };
        let button = |x: f64, y: f64, w: f64, h: f64, (r, g, b): (f64, f64, f64)| -> Result<()> {
            cr.rectangle(x, y, w, h);
            cr.set_source_rgb(r, g, b);
            cr.fill_preserve()?;
            cr.set_source_rgb(1.0, 1.0, 1.0);
            cr.set_line_width(4.0);
            cr.stroke()?;
            Ok(())
        };
        cr.set_source_rgb(0.094, 0.11, 0.149);
        cr.paint()?;
        cr.rectangle(0.0, 0.0, 1280.0, 44.0);
        cr.set_source_rgb(0.059, 0.071, 0.098);
        cr.fill()?;
        let header = if self.demo {
            format!(
                "freefall Sandbox  |  Step {}/3  |  frame={}",
                self.step, self.frame
            )
        } else {
            "freefall Sandbox".to_string()
        };
        text(18.0, 12.0, 16.0, &header)?;
        match self.step {
            _ if !self.demo => {
                button(160.0, 290.0, 300.0, 140.0, (0.14, 0.69, 0.37))?;
                text(274.0, 348.0, 20.0, "Green")?;
                button(800.0, 410.0, 320.0, 140.0, (0.18, 0.47, 0.9))?;
                text(936.0, 468.0, 20.0, "Blue")?;
                match self.step {
                    2 => text(206.0, 450.0, 18.0, "Green selected")?,
                    3 => text(884.0, 570.0, 18.0, "Blue selected")?,
                    _ => {}
                }
            }
            1 => {
                text(
                    140.0,
                    180.0,
                    22.0,
                    "TASK STEP 1: Click the GREEN button on the LEFT.",
                )?;
                button(160.0, 290.0, 300.0, 140.0, (0.14, 0.69, 0.37))?;
                text(215.0, 348.0, 20.0, "STEP 1: CLICK ME")?;
            }
            2 => {
                text(140.0, 120.0, 22.0, "STEP 1 COMPLETE!")?;
                text(
                    140.0,
                    180.0,
                    22.0,
                    "TASK STEP 2: Now click the BLUE button on the RIGHT.",
                )?;
                button(800.0, 410.0, 320.0, 140.0, (0.18, 0.47, 0.9))?;
                text(878.0, 468.0, 20.0, "STEP 2: FINISH")?;
            }
            _ => {
                button(280.0, 240.0, 720.0, 220.0, (0.12, 0.35, 0.22))?;
                text(395.0, 317.0, 21.0, "ALL STEPS COMPLETE! YOU MAY STOP NOW.")?;
            }
        }
        if !self.typed.is_empty() {
            let visible: String = self
                .typed
                .chars()
                .filter(|&c| c != '\0')
                .take(500)
                .collect();
            text(110.0, 620.0, 18.0, &format!("Typed: {visible}"))?;
        }
        self.ink.paint(&cr, width, height)?;
        cr.translate(self.cursor.x as f64, self.cursor.y as f64);
        cr.move_to(0.0, 0.0);
        cr.line_to(16.0, 12.0);
        cr.line_to(6.0, 14.0);
        cr.line_to(2.0, 22.0);
        cr.close_path();
        cr.set_source_rgb(1.0, 0.27, 0.27);
        cr.fill_preserve()?;
        cr.set_source_rgb(1.0, 1.0, 1.0);
        cr.set_line_width(1.0);
        cr.stroke()?;
        drop(cr);

        let pixels = image.take_data()?;
        let mut rgb = Vec::with_capacity((width * height * 3) as usize);
        for &pixel in pixels.as_chunks::<4>().0 {
            rgb.extend_from_slice(&u32::from_ne_bytes(pixel).to_be_bytes()[1..]);
        }
        let mut jpeg = vec![];
        JpegEncoder::new_with_quality(&mut jpeg, 85).encode(
            &rgb,
            SCREEN.width,
            SCREEN.height,
            ExtendedColorType::Rgb8,
        )?;
        Ok(jpeg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_clicks_inside_the_current_button_advance() -> Result<()> {
        let mut sandbox = Sandbox::new(true);
        assert_eq!(
            sandbox.execute(&json!({"type":"computer.click","x":960,"y":480}))?,
            1
        );
        assert_eq!(
            sandbox.execute(
                &json!({"type":"computer.move","x":{"absolute":310},"y":{"absolute":360}})
            )?,
            1
        );
        assert_eq!(sandbox.execute(&json!({"type":"computer.click"}))?, 2);
        assert_eq!(
            sandbox.execute(
                &json!({"type":"computer.click","x":{"absolute":960},"y":{"absolute":480}})
            )?,
            3
        );
        assert!(sandbox.frame()?.starts_with(&[0xff, 0xd8]));
        Ok(())
    }

    #[test]
    fn label_renders_in_jpeg_without_typing() -> Result<()> {
        let mut sandbox = Sandbox::new(false);
        sandbox.execute(&json!({"type":"computer.ink","tool":"text1","text":"Hello World","color":"cyan","points":["160,250"],"size":28}))?;
        assert!(sandbox.typed.is_empty());
        let mut frame = image::load_from_memory(&sandbox.frame()?)?;
        let label = frame.crop(160, 250, 220, 33).to_rgb8();
        assert!(
            label
                .pixels()
                .filter(|p| p[0] < 100 && p[1] > 150 && p[2] > 150)
                .count()
                > 250
        );
        sandbox.execute(&json!({"type":"computer.text","text":"Typed"}))?;
        assert_eq!(sandbox.typed, "Typed");
        Ok(())
    }
}
