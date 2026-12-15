use std::{
    env,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use image::{ImageFormat, RgbaImage, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde_json::Value;
use tokio::sync::watch;

#[cfg(target_os = "linux")]
use super::portal::{PortalCapture, PortalOpenResult};
use crate::{
    cursor::Cursor,
    ink::Ink,
    options::executable,
    process::{command, output, run},
    protocol::Screen,
    renderer::Renderer,
};

pub type Dimensions = Arc<RwLock<(u32, u32)>>;

const WAYLAND_CAPTURE_AUTO: u8 = 0;
const WAYLAND_CAPTURE_GRIM: u8 = 1;
const WAYLAND_CAPTURE_XCAP: u8 = 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Compositor {
    Hyprland,
    Sway,
    GnomeWayland,
    KdeWayland,
    GenericWayland,
    X11,
    Windows,
    None,
}

impl Compositor {
    pub fn is_wayland(self) -> bool {
        matches!(
            self,
            Self::Hyprland
                | Self::Sway
                | Self::GnomeWayland
                | Self::KdeWayland
                | Self::GenericWayland
        )
    }

    pub fn uses_portal(self) -> bool {
        matches!(self, Self::GnomeWayland | Self::KdeWayland)
    }
}

fn env_non_empty(key: &str) -> bool {
    env::var_os(key).is_some_and(|v| !v.is_empty())
}

fn env_string(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.is_empty())
}

pub(crate) fn current_compositor() -> Compositor {
    detect_compositor(
        env_non_empty("SWAYSOCK"),
        env_non_empty("HYPRLAND_INSTANCE_SIGNATURE"),
        executable("hyprctl").is_some(),
        env_non_empty("WAYLAND_DISPLAY"),
        env_non_empty("DISPLAY"),
        env_string("XDG_CURRENT_DESKTOP").as_deref(),
        env_string("DESKTOP_SESSION").as_deref(),
    )
}

fn desktop_matches(value: Option<&str>, needle: &str) -> bool {
    value.is_some_and(|raw| {
        raw.split(':').any(|part| {
            let trimmed = part.trim();
            trimmed.eq_ignore_ascii_case(needle)
                || trimmed
                    .to_ascii_lowercase()
                    .starts_with(&needle.to_ascii_lowercase())
        })
    })
}

pub(crate) fn detect_compositor(
    has_swaysock: bool,
    has_hyprland_sig: bool,
    has_hyprctl: bool,
    has_wayland_display: bool,
    has_x11_display: bool,
    xdg_current_desktop: Option<&str>,
    desktop_session: Option<&str>,
) -> Compositor {
    if has_swaysock {
        Compositor::Sway
    } else if has_hyprland_sig && has_hyprctl {
        Compositor::Hyprland
    } else if has_wayland_display {
        if desktop_matches(xdg_current_desktop, "gnome")
            || desktop_matches(desktop_session, "gnome")
        {
            Compositor::GnomeWayland
        } else if desktop_matches(xdg_current_desktop, "kde")
            || desktop_matches(desktop_session, "plasma")
            || desktop_matches(desktop_session, "kde")
        {
            Compositor::KdeWayland
        } else {
            Compositor::GenericWayland
        }
    } else if has_x11_display {
        Compositor::X11
    } else {
        Compositor::None
    }
}

pub(crate) fn scale_screen(width: u32, height: u32) -> Result<Screen> {
    ensure!(
        (1..=65536).contains(&width) && (1..=65536).contains(&height),
        "Invalid monitor size"
    );
    let scaled_width = (f64::from(width) * 720.0 / f64::from(height)).round() as u32;
    ensure!(
        (2..=8192).contains(&scaled_width),
        "Unsupported display aspect ratio"
    );
    Ok(Screen {
        width: scaled_width.next_multiple_of(2),
        height: 720,
        ink: false,
    })
}

#[derive(Clone, Copy, Debug)]
struct MonitorGeometry {
    dimensions: (u32, u32),
    offset: (i32, i32),
    screen: Screen,
}

fn xcap_geometry(
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    scale_factor: f32,
    scale_to_pixels: bool,
) -> Result<MonitorGeometry> {
    let scale = if scale_to_pixels && scale_factor.is_finite() && scale_factor > 0.0 {
        f64::from(scale_factor)
    } else {
        1.0
    };
    let w = (f64::from(width) * scale).round() as u32;
    let h = (f64::from(height) * scale).round() as u32;
    let offset = (
        (f64::from(x) * scale).round() as i32,
        (f64::from(y) * scale).round() as i32,
    );
    let screen = scale_screen(w, h)?;
    Ok(MonitorGeometry {
        dimensions: (w, h),
        offset,
        screen,
    })
}

#[derive(Clone)]
pub struct Monitor {
    pub compositor: Compositor,
    pub output: Option<String>,
    pub logical_rect: Option<(i32, i32, u32, u32)>,
    pub offset: (i32, i32),
    pub dimensions: Dimensions,
    pub screen: Screen,
    #[cfg(not(windows))]
    xcap: Option<xcap::Monitor>,
    #[cfg(windows)]
    xcap_target: Option<(u32, i32, i32)>,
    #[cfg(target_os = "linux")]
    portal: Option<PortalCapture>,
    wayland_capture: Arc<AtomicU8>,
}

impl Monitor {
    pub(crate) fn default_for(compositor: Compositor) -> Self {
        Self {
            compositor,
            output: None,
            logical_rect: None,
            offset: (0, 0),
            dimensions: Arc::new(RwLock::new((1280, 720))),
            screen: Screen {
                width: 1280,
                height: 720,
                ink: false,
            },
            #[cfg(not(windows))]
            xcap: None,
            #[cfg(windows)]
            xcap_target: None,
            #[cfg(target_os = "linux")]
            portal: None,
            wayland_capture: Arc::new(AtomicU8::new(WAYLAND_CAPTURE_AUTO)),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn from_portal(compositor: Compositor, opened: &PortalOpenResult) -> Self {
        let offset = opened.logical_rect.map_or((0, 0), |(x, y, _, _)| (x, y));
        Self {
            compositor,
            output: None,
            logical_rect: opened.logical_rect,
            offset,
            dimensions: Arc::new(RwLock::new(opened.dimensions)),
            screen: opened.screen,
            xcap: None,
            portal: Some(opened.capture.clone()),
            wayland_capture: Arc::new(AtomicU8::new(WAYLAND_CAPTURE_AUTO)),
        }
    }

    pub async fn detect() -> Result<Self> {
        let compositor = current_compositor();
        match compositor {
            Compositor::Hyprland => {
                let data = run("hyprctl", &["monitors", "-j"]).await?;
                Self::hyprland(&serde_json::from_str(&data)?)
            }
            Compositor::X11 => {
                tokio::task::spawn_blocking(move || Self::detect_xcap_sync(Compositor::X11))
                    .await
                    .context("X11 monitor detection task failed")?
            }
            Compositor::GenericWayland => {
                match tokio::task::spawn_blocking(move || {
                    Self::detect_xcap_sync(Compositor::GenericWayland)
                })
                .await
                {
                    Ok(Ok(monitor)) => Ok(monitor),
                    _ => Ok(Self::default_for(Compositor::GenericWayland)),
                }
            }
            Compositor::GnomeWayland
            | Compositor::KdeWayland
            | Compositor::Sway
            | Compositor::Windows
            | Compositor::None => Ok(Self::default_for(compositor)),
        }
    }

    pub async fn detect_windows() -> Result<Self> {
        tokio::task::spawn_blocking(|| Self::detect_xcap_sync(Compositor::Windows))
            .await
            .context("Windows monitor detection task failed")?
    }

    fn detect_xcap_sync(compositor: Compositor) -> Result<Self> {
        let monitors = xcap::Monitor::all().context("Failed to enumerate monitors via xcap")?;
        let target = monitors
            .iter()
            .find(|m| m.is_primary().unwrap_or(false))
            .or_else(|| monitors.first())
            .context("No monitor reported by xcap")?
            .clone();
        let name = target.name().unwrap_or_else(|_| "unknown".to_owned());
        let width = target.width().context("Missing xcap monitor width")?;
        let height = target.height().context("Missing xcap monitor height")?;
        let x = target.x().unwrap_or(0);
        let y = target.y().unwrap_or(0);
        let scale_factor = target.scale_factor().unwrap_or(1.0);
        let MonitorGeometry {
            dimensions: (w, h),
            offset,
            screen,
        } = xcap_geometry(
            width,
            height,
            x,
            y,
            scale_factor,
            compositor == Compositor::X11,
        )?;
        let (tag, label) = match compositor {
            Compositor::Windows => ("WINDOWS", "Windows"),
            Compositor::X11 => ("LINUX", "X11"),
            _ => ("LINUX", "Wayland"),
        };
        println!(
            "[{tag}] {label} monitor {name}: {w}x{h} at {offset:?} -> {}x{}",
            screen.width, screen.height
        );
        #[cfg(windows)]
        let xcap_target = Some((
            target.id().unwrap_or(0),
            offset.0.saturating_add((w / 2) as i32),
            offset.1.saturating_add((h / 2) as i32),
        ));
        Ok(Self {
            compositor,
            output: None,
            logical_rect: None,
            offset,
            dimensions: Arc::new(RwLock::new((w, h))),
            screen,
            #[cfg(not(windows))]
            xcap: Some(target),
            #[cfg(windows)]
            xcap_target,
            #[cfg(target_os = "linux")]
            portal: None,
            wayland_capture: Arc::new(AtomicU8::new(WAYLAND_CAPTURE_AUTO)),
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
        let screen = scale_screen(w, h)?;
        println!(
            "[LINUX] Hyprland monitor {name}: {w}x{h} at {offset:?} -> {}x{}",
            screen.width, screen.height
        );
        Ok(Self {
            compositor: Compositor::Hyprland,
            output: Some(name.to_owned()),
            logical_rect: Some((offset.0, offset.1, w, h)),
            offset,
            dimensions: Arc::new(RwLock::new((w, h))),
            screen,
            #[cfg(not(windows))]
            xcap: None,
            #[cfg(windows)]
            xcap_target: None,
            #[cfg(target_os = "linux")]
            portal: None,
            wayland_capture: Arc::new(AtomicU8::new(WAYLAND_CAPTURE_GRIM)),
        })
    }

    fn has_xcap(&self) -> bool {
        #[cfg(not(windows))]
        {
            self.xcap.is_some()
        }
        #[cfg(windows)]
        {
            self.xcap_target.is_some()
        }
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
pub(crate) enum Source {
    #[cfg(test)]
    Unavailable(Arc<std::sync::atomic::AtomicUsize>),
    Sandbox(Renderer),
    Linux(Monitor),
    Windows(Monitor),
    Android(Screen, Dimensions),
}

#[derive(Clone)]
pub(crate) struct ActionBanner(Arc<Value>);

impl ActionBanner {
    pub(crate) fn new(text: String, color: &str) -> Self {
        Self(Arc::new(serde_json::json!({
            "type":"annotations.label", "x":36, "y":94, "size":28, "color":color, "text":text
        })))
    }

    fn composite(self, jpeg: Vec<u8>) -> Result<Vec<u8>> {
        let rgba = image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg)?.into_rgba8();
        let (w, h) = rgba.dimensions();
        let mut frame = tiny_skia::Pixmap::from_vec(
            rgba.into_raw(),
            tiny_skia::IntSize::from_wh(w, h).context("Empty capture")?,
        )
        .context("Invalid capture pixels")?;
        Ink::new(w, h).draw_shape(&mut frame, tiny_skia::Transform::identity(), &self.0)?;
        let rgba = RgbaImage::from_raw(w, h, frame.take()).context("Invalid banner pixels")?;
        let mut encoded = Vec::new();
        JpegEncoder::new_with_quality(&mut encoded, 80).encode_image(&rgba)?;
        Ok(encoded)
    }
}

#[derive(Clone)]
pub struct Capture {
    source: Source,
    banner: watch::Sender<(u64, Option<ActionBanner>)>,
}

impl Capture {
    pub(crate) fn new(source: Source) -> Self {
        Self {
            source,
            banner: watch::Sender::new((0, None)),
        }
    }

    pub(crate) fn clear_banner(&self) -> u64 {
        let mut next = 0;
        self.banner.send_modify(|(revision, current)| {
            *revision += 1;
            *current = None;
            next = *revision;
        });
        next
    }

    pub(super) fn has_banner(&self) -> bool {
        self.banner.borrow().1.is_some()
    }

    pub(crate) fn set_banner_if_unchanged(&self, expected: u64, banner: ActionBanner) {
        self.banner.send_if_modified(|(revision, current)| {
            if *revision != expected {
                return false;
            }
            *revision += 1;
            *current = Some(banner);
            true
        });
    }

    pub(crate) fn watch_banner(&self) -> watch::Receiver<(u64, Option<ActionBanner>)> {
        self.banner.subscribe()
    }

    pub(crate) fn banner_revision(&self) -> u64 {
        self.banner.borrow().0
    }

    pub async fn jpeg(&self) -> Result<Vec<u8>> {
        let jpeg = self.source.jpeg().await?;
        let Some(banner) = self.banner.borrow().1.clone() else {
            return Ok(jpeg);
        };
        tokio::task::spawn_blocking(move || banner.composite(jpeg)).await?
    }
}

impl Source {
    async fn jpeg(&self) -> Result<Vec<u8>> {
        let (data, format, screen, dimensions) = match self {
            #[cfg(test)]
            Self::Unavailable(attempts) => {
                attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                anyhow::bail!("No display")
            }
            Self::Sandbox(renderer) => return renderer.frame().await,
            Self::Linux(monitor) => match monitor.compositor {
                Compositor::None => {
                    bail!("Wayland display required (or X11 DISPLAY) for Linux capture");
                }
                Compositor::Sway | Compositor::Hyprland => return capture_grim(monitor).await,
                Compositor::GnomeWayland | Compositor::KdeWayland => {
                    #[cfg(target_os = "linux")]
                    {
                        let portal = monitor.portal.as_ref().context(
                            "XDG Desktop Portal PipeWire capture session not initialized",
                        )?;
                        return portal
                            .jpeg(monitor.screen, monitor.dimensions.clone())
                            .await;
                    }
                    #[cfg(not(target_os = "linux"))]
                    bail!("Wayland portal capture is only supported on Linux");
                }
                Compositor::X11 | Compositor::Windows => return capture_xcap(monitor).await,
                Compositor::GenericWayland => {
                    #[cfg(target_os = "linux")]
                    if let Some(portal) = &monitor.portal {
                        return portal
                            .jpeg(monitor.screen, monitor.dimensions.clone())
                            .await;
                    }
                    return capture_generic_wayland(monitor).await;
                }
            },
            Self::Windows(monitor) => return capture_xcap(monitor).await,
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

async fn capture_grim(monitor: &Monitor) -> Result<Vec<u8>> {
    ensure!(
        env_non_empty("WAYLAND_DISPLAY"),
        "Wayland display required for Linux capture"
    );
    let mut cmd = command("grim");
    cmd.args(["-c", "-t", "jpeg", "-q", "75"]);
    if let Some(output) = &monitor.output {
        let scale = monitor.screen.height as f64 / monitor.dimensions.read().unwrap().1 as f64;
        cmd.arg("-o").arg(output).arg("-s").arg(scale.to_string());
    }
    let bytes = output(cmd.arg("-"), Duration::from_millis(1500)).await?;
    let screen = monitor.screen;
    let dimensions = monitor.output.is_none().then(|| monitor.dimensions.clone());
    tokio::task::spawn_blocking(move || convert(bytes, ImageFormat::Jpeg, screen, dimensions))
        .await?
}

async fn capture_xcap(monitor: &Monitor) -> Result<Vec<u8>> {
    let screen = monitor.screen;
    let dimensions = monitor.dimensions.clone();
    #[cfg(not(windows))]
    {
        let xcap_monitor = monitor
            .xcap
            .clone()
            .context("No xcap monitor available for screen capture")?;
        tokio::task::spawn_blocking(move || {
            let image = xcap_monitor
                .capture_image()
                .context("xcap monitor capture failed")?;
            encode_rgba(image, screen, Some(dimensions))
        })
        .await?
    }
    #[cfg(windows)]
    {
        let (id, cx, cy) = monitor
            .xcap_target
            .context("No xcap monitor available for screen capture")?;
        tokio::task::spawn_blocking(move || {
            let xcap_monitor = xcap::Monitor::from_point(cx, cy)
                .ok()
                .or_else(|| {
                    xcap::Monitor::all().ok().and_then(|list| {
                        list.iter()
                            .find(|m| m.id().ok() == Some(id))
                            .or_else(|| list.iter().find(|m| m.is_primary().unwrap_or(false)))
                            .or_else(|| list.first())
                            .cloned()
                    })
                })
                .context("Windows monitor no longer available for capture")?;
            let image = xcap_monitor
                .capture_image()
                .context("xcap monitor capture failed")?;
            encode_rgba(image, screen, Some(dimensions))
        })
        .await?
    }
}

async fn capture_generic_wayland(monitor: &Monitor) -> Result<Vec<u8>> {
    ensure!(
        env_non_empty("WAYLAND_DISPLAY"),
        "Wayland display required for Linux capture"
    );
    match monitor.wayland_capture.load(Ordering::Relaxed) {
        WAYLAND_CAPTURE_GRIM => capture_grim(monitor).await,
        WAYLAND_CAPTURE_XCAP => capture_xcap(monitor).await,
        _ => {
            if executable("grim").is_some() {
                match capture_grim(monitor).await {
                    Ok(frame) => {
                        monitor
                            .wayland_capture
                            .store(WAYLAND_CAPTURE_GRIM, Ordering::Relaxed);
                        return Ok(frame);
                    }
                    Err(grim_err) => {
                        if monitor.has_xcap() {
                            match capture_xcap(monitor).await {
                                Ok(frame) => {
                                    monitor
                                        .wayland_capture
                                        .store(WAYLAND_CAPTURE_XCAP, Ordering::Relaxed);
                                    return Ok(frame);
                                }
                                Err(xcap_err) => {
                                    bail!(
                                        "Wayland capture failed via grim ({grim_err:#}) and xcap ({xcap_err:#})"
                                    );
                                }
                            }
                        }
                        return Err(grim_err);
                    }
                }
            }
            if monitor.has_xcap() {
                let frame = capture_xcap(monitor).await?;
                monitor
                    .wayland_capture
                    .store(WAYLAND_CAPTURE_XCAP, Ordering::Relaxed);
                Ok(frame)
            } else {
                bail!(
                    "Wayland capture unavailable: install grim (wlroots) or run with XDG Desktop Portal / xcap support"
                );
            }
        }
    }
}

pub(crate) fn encode_rgba(
    image: RgbaImage,
    screen: Screen,
    dimensions: Option<Dimensions>,
) -> Result<Vec<u8>> {
    let source = image.dimensions();
    ensure!(
        source.0 > 0
            && source.1 > 0
            && u64::from(source.0) * u64::from(source.1) <= 64 * 1024 * 1024,
        "Invalid capture dimensions"
    );
    let dynamic = image::DynamicImage::ImageRgba8(image);
    let rgb = if source == (screen.width, screen.height) {
        dynamic.into_rgb8()
    } else {
        dynamic
            .resize_exact(screen.width, screen.height, FilterType::Triangle)
            .into_rgb8()
    };
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&rgb)?;
    if let Some(size) = dimensions {
        *size.write().unwrap() = source;
    }
    Ok(jpeg)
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

    #[cfg(unix)]
    async fn action_desktop() -> Result<crate::backend::Backend> {
        use crate::{
            backend::{Backend, Input, Windows},
            options::Options,
        };
        use clap::Parser;

        let mut desktop = Backend::open(&Options::parse_from(["freefall", "--ui"])).await?;
        desktop.input = Input::Windows(Box::new(Windows::new(Monitor::default_for(
            Compositor::Windows,
        ))));
        Ok(desktop)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_clear_invalidates_an_in_flight_action() -> Result<()> {
        let mut desktop = action_desktop().await?;
        let dir = tempfile::tempdir()?;
        let release = dir.path().join("release");
        desktop.actions = serde_json::from_value(json!({
            "list": {"description":"List", "argv":["sh","-c",
                r#"while [ ! -f "$1" ]; do sleep 0.01; done; echo windows"#, "list", release]}
        }))?;
        let capture = desktop.capture.clone();
        let plain = capture.jpeg().await?;
        let list = json!({"type":"computer.text","text":"@ff list"});
        let mut action = std::pin::pin!(desktop.execute(&list));
        assert!(futures_util::poll!(&mut action).is_pending());
        capture.clear_banner();
        std::fs::write(release, "")?;
        action.await?;
        assert!(capture.jpeg().await? == plain);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_wait_and_sleep_preserve_action_output() -> Result<()> {
        let mut desktop = action_desktop().await?;
        desktop.actions = serde_json::from_value(json!({
            "list": {"description":"List", "argv":["sh","-c","echo windows"]}
        }))?;
        let capture = desktop.capture.clone();
        let plain = capture.jpeg().await?;
        let list = json!({"type":"computer.text","text":"@ff list"});
        desktop.execute(&list).await?;
        for kind in ["computer.wait", "computer.sleep"] {
            desktop.execute(&json!({"type":kind,"ms":0})).await?;
            assert!(capture.jpeg().await? != plain);
        }
        desktop.execute(&json!({"type":"computer.stop"})).await?;
        assert!(capture.jpeg().await? == plain);
        desktop.execute(&list).await?;
        desktop.reset().await;
        assert!(capture.jpeg().await? == plain);
        Ok(())
    }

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

    #[test]
    fn compositor_detection_prioritizes_sway_hyprland_gnome_kde_wayland_x11_and_none() {
        assert_eq!(
            detect_compositor(true, true, true, true, true, Some("GNOME"), Some("gnome")),
            Compositor::Sway
        );
        assert_eq!(
            detect_compositor(false, true, true, true, true, Some("KDE"), Some("plasma")),
            Compositor::Hyprland
        );
        assert_eq!(
            detect_compositor(false, false, false, true, true, Some("ubuntu:GNOME"), None),
            Compositor::GnomeWayland
        );
        assert_eq!(
            detect_compositor(
                false,
                false,
                false,
                true,
                false,
                None,
                Some("gnome-wayland")
            ),
            Compositor::GnomeWayland
        );
        assert_eq!(
            detect_compositor(false, false, false, true, true, Some("KDE"), None),
            Compositor::KdeWayland
        );
        assert_eq!(
            detect_compositor(
                false,
                false,
                false,
                true,
                false,
                None,
                Some("plasmawayland")
            ),
            Compositor::KdeWayland
        );
        assert_eq!(
            detect_compositor(false, true, false, true, true, None, None),
            Compositor::GenericWayland
        );
        assert_eq!(
            detect_compositor(false, false, false, true, false, None, None),
            Compositor::GenericWayland
        );
        assert_eq!(
            detect_compositor(false, false, false, false, true, Some("GNOME"), None),
            Compositor::X11
        );
        assert_eq!(
            detect_compositor(false, false, false, false, false, None, None),
            Compositor::None
        );
        assert!(Compositor::Sway.is_wayland());
        assert!(Compositor::Hyprland.is_wayland());
        assert!(Compositor::GnomeWayland.is_wayland());
        assert!(Compositor::KdeWayland.is_wayland());
        assert!(Compositor::GenericWayland.is_wayland());
        assert!(Compositor::GnomeWayland.uses_portal());
        assert!(Compositor::KdeWayland.uses_portal());
        assert!(!Compositor::Hyprland.uses_portal());
        assert!(!Compositor::X11.is_wayland());
        assert!(!Compositor::None.is_wayland());
    }

    #[test]
    fn xcap_geometry_scales_aspect_ratio_even_widths_and_signed_offsets() -> Result<()> {
        let geom = xcap_geometry(1366, 768, -1366, -120, 1.0, true)?;
        assert_eq!(geom.dimensions, (1366, 768));
        assert_eq!(geom.offset, (-1366, -120));
        assert_eq!((geom.screen.width, geom.screen.height), (1282, 720));
        assert_eq!(geom.screen.width % 2, 0);

        let hidpi = xcap_geometry(1920, 1080, -1920, 0, 2.0, true)?;
        assert_eq!(hidpi.dimensions, (3840, 2160));
        assert_eq!(hidpi.offset, (-3840, 0));
        assert_eq!((hidpi.screen.width, hidpi.screen.height), (1280, 720));

        let wayland = xcap_geometry(2560, 1600, -2560, 40, 1.5, false)?;
        assert_eq!(wayland.dimensions, (2560, 1600));
        assert_eq!(wayland.offset, (-2560, 40));
        assert_eq!((wayland.screen.width, wayland.screen.height), (1152, 720));

        assert!(xcap_geometry(0, 720, 0, 0, 1.0, true).is_err());
        assert!(xcap_geometry(1, 65536, 0, 0, 1.0, true).is_err());
        Ok(())
    }

    #[test]
    fn encode_rgba_produces_rgb_jpeg_and_updates_dimensions() -> Result<()> {
        let dims = Arc::new(RwLock::new((0, 0)));
        let screen = scale_screen(1920, 1080)?;
        let image = RgbaImage::from_pixel(320, 180, image::Rgba([40, 160, 220, 255]));
        let jpeg = encode_rgba(image, screen, Some(dims.clone()))?;
        assert_eq!(*dims.read().unwrap(), (320, 180));
        let decoded = image::load_from_memory(&jpeg)?.to_rgb8();
        assert_eq!(decoded.dimensions(), (1280, 720));
        Ok(())
    }

    #[test]
    fn capture_remains_clone_send_sync() {
        fn assert_traits<T: Clone + Send + Sync>() {}
        assert_traits::<Capture>();
        assert_traits::<Monitor>();
    }
}
