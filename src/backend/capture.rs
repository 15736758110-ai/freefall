use std::{
    env,
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use image::{ImageFormat, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde_json::Value;

use crate::{
    cursor::Cursor,
    options::executable,
    process::{command, output, run},
    protocol::Screen,
    renderer::Renderer,
};

pub type Dimensions = Arc<RwLock<(u32, u32)>>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Compositor {
    Hyprland,
    Sway,
    Other,
}

#[derive(Clone)]
pub struct Monitor {
    pub compositor: Compositor,
    pub output: Option<String>,
    pub offset: (i32, i32),
    pub dimensions: Dimensions,
    pub screen: Screen,
}

impl Monitor {
    pub async fn detect() -> Result<Self> {
        let compositor = if env::var_os("SWAYSOCK").is_some() {
            Compositor::Sway
        } else if env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
            && executable("hyprctl").is_some()
        {
            Compositor::Hyprland
        } else {
            Compositor::Other
        };
        if compositor == Compositor::Hyprland {
            let data = run("hyprctl", &["monitors", "-j"]).await?;
            return Self::hyprland(&serde_json::from_str(&data)?);
        }
        Ok(Self {
            compositor,
            output: None,
            offset: (0, 0),
            dimensions: Arc::new(RwLock::new((1280, 720))),
            screen: Screen {
                width: 1280,
                height: 720,
                ink: false,
            },
        })
    }

    fn hyprland(list: &Value) -> Result<Self> {
        let outputs = list.as_array().context("No Hyprland outputs")?;
        let target = outputs
            .iter()
            .find(|v| v["focused"] == true)
            .or_else(|| outputs.first())
            .context("No Hyprland monitor")?;
        let name = target["name"].as_str().context("Missing monitor name")?;
        let scale = target["scale"].as_f64().unwrap_or(1.0);
        ensure!(scale.is_finite() && scale > 0.0, "Invalid monitor scale");
        let dimension = |key: &str| -> Result<u32> {
            let d = (target[key].as_f64().context("Missing output size")? / scale).round() as u32;
            ensure!((1..=65536).contains(&d), "Invalid monitor size");
            Ok(d)
        };
        let (mut w, mut h) = (dimension("width")?, dimension("height")?);
        if target["transform"].as_u64().unwrap_or_default() % 2 == 1 {
            std::mem::swap(&mut w, &mut h);
        }
        let offset = (
            target["x"].as_i64().unwrap_or(0) as i32,
            target["y"].as_i64().unwrap_or(0) as i32,
        );
        let width = (w as f64 * 720.0 / h as f64).round() as u32;
        ensure!(
            (2..=8192).contains(&width),
            "Unsupported display aspect ratio"
        );
        let screen = Screen {
            width: width.next_multiple_of(2),
            height: 720,
            ink: false,
        };
        println!(
            "[LINUX] Hyprland monitor {name}: {w}x{h} at {offset:?} -> {}x{}",
            screen.width, screen.height
        );
        Ok(Self {
            compositor: Compositor::Hyprland,
            output: Some(name.to_owned()),
            offset,
            dimensions: Arc::new(RwLock::new((w, h))),
            screen,
        })
    }

    pub fn position(&self, cursor: Cursor) -> (i32, i32) {
        let (x, y) = cursor.scale(self.screen, *self.dimensions.read().unwrap());
        (
            x.saturating_add(self.offset.0),
            y.saturating_add(self.offset.1),
        )
    }
}

#[derive(Clone)]
pub enum Capture {
    #[cfg(test)]
    Unavailable(Arc<std::sync::atomic::AtomicUsize>),
    Sandbox(Renderer),
    Linux(Monitor),
    Android(Screen, Dimensions),
}

impl Capture {
    pub async fn jpeg(&self) -> Result<Vec<u8>> {
        let (data, format, screen, dimensions) = match self {
            #[cfg(test)]
            Self::Unavailable(attempts) => {
                attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                anyhow::bail!("No display")
            }
            Self::Sandbox(renderer) => return renderer.frame().await,
            Self::Linux(monitor) => {
                ensure!(
                    env::var_os("WAYLAND_DISPLAY").is_some(),
                    "Wayland display required for Linux capture"
                );
                let mut cmd = command("grim");
                cmd.args(["-c", "-t", "jpeg", "-q", "75"]);
                if let Some(output) = &monitor.output {
                    let scale =
                        monitor.screen.height as f64 / monitor.dimensions.read().unwrap().1 as f64;
                    cmd.arg("-o").arg(output).arg("-s").arg(scale.to_string());
                }
                let bytes = output(cmd.arg("-"), Duration::from_millis(1500)).await?;
                (
                    bytes,
                    ImageFormat::Jpeg,
                    monitor.screen,
                    monitor.output.is_none().then(|| monitor.dimensions.clone()),
                )
            }
            Self::Android(screen, dimensions) => {
                let bytes = output(
                    command("adb").args(["exec-out", "screencap", "-p"]),
                    Duration::from_secs(3),
                )
                .await?;
                (bytes, ImageFormat::Png, *screen, Some(dimensions.clone()))
            }
        };
        tokio::task::spawn_blocking(move || convert(data, format, screen, dimensions)).await?
    }
}

fn convert(
    data: Vec<u8>,
    format: ImageFormat,
    screen: Screen,
    dimensions: Option<Dimensions>,
) -> Result<Vec<u8>> {
    let source =
        image::ImageReader::with_format(std::io::Cursor::new(&data), format).into_dimensions()?;
    ensure!(
        source.0 > 0
            && source.1 > 0
            && u64::from(source.0) * u64::from(source.1) <= 64 * 1024 * 1024,
        "Invalid capture dimensions"
    );
    let frame = if format == ImageFormat::Jpeg
        && source == (screen.width, screen.height)
        && data.ends_with(&[0xff, 0xd9])
    {
        data
    } else {
        let image = image::load_from_memory_with_format(&data, format)?;
        let scaled = image
            .resize_exact(screen.width, screen.height, FilterType::Triangle)
            .into_rgb8();
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&scaled)?;
        jpeg
    };
    if let Some(size) = dimensions {
        *size.write().unwrap() = source;
    }
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn monitor_coordinates_use_focused_output_scale_and_signed_offsets() -> Result<()> {
        let monitor = Monitor::hyprland(
            &json!([{"name":"other"},{"focused":true,"name":"DP-2","width":4300,"height":1800,"scale":1.25,"x":-3440,"y":-120}]),
        )?;
        assert_eq!(monitor.output.as_deref(), Some("DP-2"));
        assert_eq!(monitor.screen.width, 1720);
        assert_eq!(monitor.position(Cursor { x: 550, y: 330 }), (-2340, 540));
        Ok(())
    }

    #[test]
    fn adb_frames_are_rgb_jpegs_and_bad_captures_never_reuse_the_previous_frame() -> Result<()> {
        let dims = Arc::new(RwLock::new((0, 0)));
        let screen = Screen {
            width: 54,
            height: 120,
            ink: false,
        };
        let image = image::RgbaImage::from_pixel(108, 240, image::Rgba([255, 120, 20, 255]));
        let mut data = std::io::Cursor::new(Vec::new());
        image.write_to(&mut data, ImageFormat::Png)?;
        let jpeg = convert(
            data.into_inner(),
            ImageFormat::Png,
            screen,
            Some(dims.clone()),
        )?;
        assert_eq!(*dims.read().unwrap(), (108, 240));
        assert_eq!(
            image::load_from_memory(&jpeg)?.to_rgb8().dimensions(),
            (54, 120)
        );
        assert!(convert(vec![], ImageFormat::Png, screen, Some(dims)).is_err());
        Ok(())
    }
}
