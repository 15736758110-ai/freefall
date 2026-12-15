//! Capture runs independently of the serial input queue, including during long drags.
mod android;
pub(crate) mod bindings;
mod capture;
mod keys;
mod linux;
mod windows;

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::time::sleep;

use crate::{
    actions::Actions,
    ink::{Tone, is_drawing},
    options::{Mode, Options},
    protocol::Screen,
    renderer::Renderer,
    sandbox,
};
use android::Android;
pub use capture::Capture;
use capture::Monitor;
use linux::Linux;
use windows::Windows;

enum Input {
    Sandbox,
    Linux(Box<Linux>),
    Windows(Box<Windows>),
    Android(Android),
    Disabled,
}

pub struct Backend {
    pub screen: Screen,
    pub capture: Capture,
    pub renderer: Option<Renderer>,
    input: Input,
    actions: Actions,
    pub step: u8,
}

impl Backend {
    pub async fn open(opts: &Options) -> Result<Self> {
        let (mut screen, capture, renderer, input) = match opts.mode {
            Mode::Sandbox => {
                let renderer = Renderer::sandbox(opts.demo() || !opts.steer_on_step2.is_empty())?;
                (
                    sandbox::SCREEN,
                    Capture::Sandbox(renderer.clone()),
                    Some(renderer),
                    Input::Sandbox,
                )
            }
            Mode::Linux => {
                let monitor = Monitor::detect().await?;
                let renderer = if !opts.no_overlay && monitor.compositor.is_wayland() {
                    match Renderer::wayland(monitor.screen, monitor.output.clone()).await {
                        Ok(renderer) => {
                            println!("[OVERLAY] Wayland layer ready");
                            Some(renderer)
                        }
                        Err(e) => {
                            eprintln!("[OVERLAY] Unavailable: {e:#}");
                            None
                        }
                    }
                } else {
                    None
                };
                let capture = Capture::Linux(monitor.clone());
                let screen = monitor.screen;
                let input = if opts.live_input {
                    Input::Linux(Box::new(Linux::new(monitor)))
                } else {
                    Input::Disabled
                };
                (screen, capture, renderer, input)
            }
            Mode::Windows => {
                let monitor = Monitor::detect_windows().await?;
                let renderer = if !opts.no_overlay {
                    let dims = *monitor.dimensions.read().unwrap();
                    match Renderer::windows(monitor.screen, monitor.offset, dims).await {
                        Ok(renderer) => {
                            println!("[OVERLAY] Windows layered overlay ready");
                            Some(renderer)
                        }
                        Err(e) => {
                            eprintln!("[OVERLAY] Unavailable: {e:#}");
                            None
                        }
                    }
                } else {
                    None
                };
                let capture = Capture::Windows(monitor.clone());
                let screen = monitor.screen;
                let input = if opts.live_input {
                    Input::Windows(Box::new(Windows::new(monitor)))
                } else {
                    Input::Disabled
                };
                (screen, capture, renderer, input)
            }
            Mode::Android => {
                let dimensions = Arc::new(RwLock::new((0, 0)));
                let screen = android::SCREEN;
                let capture = Capture::Android(screen, dimensions.clone());
                let input = if opts.live_input {
                    Input::Android(Android::new(dimensions))
                } else {
                    Input::Disabled
                };
                (screen, capture, None, input)
            }
        };
        screen.ink = renderer.is_some();
        Ok(Self {
            screen,
            capture,
            renderer,
            input,
            actions: opts.actions.clone(),
            step: 1,
        })
    }

    pub fn modifiers(&self) -> &[String] {
        match &self.input {
            Input::Linux(linux) => &linux.modifiers,
            Input::Windows(windows) => &windows.modifiers,
            _ => &[],
        }
    }

    pub async fn status(&self, text: &str, tone: Tone) {
        if let Some(renderer) = &self.renderer
            && let Err(e) = renderer.status(text, tone).await
        {
            eprintln!("[OVERLAY] Status failed: {e:#}");
        }
    }

    pub async fn execute(&mut self, cmd: &Value) -> Result<()> {
        let kind = cmd["type"].as_str().context("Missing command type")?;
        if is_drawing(kind) {
            self.renderer
                .as_ref()
                .context("Overlay unavailable")?
                .apply(cmd)
                .await?;
            return Ok(());
        }
        match kind {
            "computer.stop" | "computer.hangup" => return Ok(()),
            "computer.wait" | "computer.sleep" => {
                let seconds = cmd["duration"]
                    .as_f64()
                    .or_else(|| cmd["seconds"].as_f64())
                    .unwrap_or_else(|| {
                        cmd["ms"].as_f64().unwrap_or(if kind == "computer.sleep" {
                            100.0
                        } else {
                            250.0
                        }) / 1000.0
                    });
                sleep(Duration::from_secs_f64(seconds.clamp(0.0, 2.0))).await;
                return Ok(());
            }
            "computer.confirm" => {
                let title = cmd["title"]
                    .as_str()
                    .or_else(|| cmd["text"].as_str())
                    .unwrap_or("Action confirmation requested");
                self.status(&format!("Confirm: {title}"), Tone::Warning)
                    .await;
                bail!("Human confirmation required");
            }
            "computer.confirm.cancel" => {
                self.status("", Tone::Info).await;
                return Ok(());
            }
            _ => {}
        }
        match &mut self.input {
            Input::Sandbox => {
                self.step = self
                    .renderer
                    .as_ref()
                    .context("Sandbox missing")?
                    .apply(cmd)
                    .await?
            }
            Input::Disabled => println!("[DRY-RUN] {kind}"),
            Input::Linux(linux) => {
                if kind == "computer.text"
                    && let Some(text) = cmd["text"].as_str()
                    && let Some(name) = self.actions.request(text)
                {
                    let renderer = self
                        .renderer
                        .as_ref()
                        .context("Local actions require an overlay")?;
                    self.actions.run(name, renderer).await?;
                } else {
                    linux.execute(kind, cmd).await?;
                }
            }
            Input::Windows(windows) => {
                if kind == "computer.text"
                    && let Some(text) = cmd["text"].as_str()
                    && let Some(name) = self.actions.request(text)
                {
                    let renderer = self
                        .renderer
                        .as_ref()
                        .context("Local actions require an overlay")?;
                    self.actions.run(name, renderer).await?;
                } else {
                    windows.execute(kind, cmd).await?;
                }
            }
            Input::Android(android) => android.execute(kind, cmd).await?,
        }
        Ok(())
    }

    pub(crate) fn discard_pending_gesture(&mut self) {
        if let Input::Android(device) = &mut self.input {
            device.cancel_drag();
        }
    }

    pub async fn reset(&mut self) {
        self.discard_pending_gesture();
        match &mut self.input {
            Input::Linux(linux) => linux.reset().await,
            Input::Windows(windows) => windows.reset().await,
            _ => {}
        }
        self.step = 1;
        if let Some(renderer) = &self.renderer
            && let Err(e) = renderer.reset().await
        {
            eprintln!("[OVERLAY] Reset failed: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::json;

    #[tokio::test]
    async fn manual_sandbox_starts_neutral_and_discards_previous_session_content() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--ui"]);
        let mut desktop = Backend::open(&opts).await?;
        let initial = desktop.capture.jpeg().await?;
        desktop
            .execute(&json!({"type":"computer.click","x":310,"y":360}))
            .await?;
        desktop
            .execute(&json!({"type":"computer.text","text":"first connection"}))
            .await?;
        desktop.status("Old reply", Tone::Info).await;
        assert!(desktop.capture.jpeg().await? != initial);
        desktop.reset().await;
        assert_eq!(desktop.step, 1);
        assert!(desktop.capture.jpeg().await? == initial);
        Ok(())
    }

    #[tokio::test]
    async fn disabled_input_accepts_ink_but_cannot_advance_the_fake_desktop() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let mut desktop = Backend::open(&opts).await?;
        desktop.input = Input::Disabled;
        desktop
            .execute(&json!({"type":"computer.click","x":310,"y":360}))
            .await?;
        desktop
            .execute(&json!({"type":"computer.text","text":"never type"}))
            .await?;
        desktop
            .execute(
                &json!({"type":"computer.ink","tool":"text1","text":"Here","points":["100,100"]}),
            )
            .await?;
        let frame = image::load_from_memory(&desktop.capture.jpeg().await?)?.to_rgb8();
        assert!(frame.get_pixel(310, 330)[1] > 145);
        assert!(frame.get_pixel(310, 330)[0] < 100);
        assert!(
            desktop
                .execute(&json!({"type":"computer.confirm","title":"Continue?"}))
                .await
                .is_err()
        );
        desktop.reset().await;
        Ok(())
    }

    #[tokio::test]
    async fn adb_is_dry_by_default_with_no_drawing() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--mode", "android"]);
        let mut device = Backend::open(&opts).await?;
        assert!(matches!(device.input, Input::Disabled));
        assert!(!device.screen.ink);
        device.execute(&json!({"type":"computer.click"})).await?;
        assert!(
            device
                .execute(&json!({"type":"computer.ink"}))
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn linux_x11_and_generic_wayland_default_to_dry_run_without_touching_host() -> Result<()>
    {
        for compositor in [
            capture::Compositor::X11,
            capture::Compositor::GenericWayland,
        ] {
            let monitor = Monitor::default_for(compositor);
            let mut backend = Backend {
                screen: monitor.screen,
                capture: Capture::Linux(monitor),
                renderer: None,
                input: Input::Disabled,
                actions: Actions::default(),
                step: 1,
            };
            backend
                .execute(&json!({"type":"computer.click","x":100,"y":100}))
                .await?;
            backend
                .execute(&json!({"type":"computer.text","text":"dry run"}))
                .await?;
            assert!(backend.modifiers().is_empty());
        }
        Ok(())
    }
}
