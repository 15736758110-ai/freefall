//! Keep rendering and platform overlay handles on one dedicated thread.
//! Each command is acknowledged after it has been applied to the sandbox or committed.
use std::{thread, time::Duration};

use anyhow::{Context, Result, bail};
use serde_json::Value;
#[cfg(any(target_os = "linux", windows))]
use tokio::runtime::Handle;
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::{ink::Tone, overlay::OutputTarget, protocol::Screen, sandbox::Sandbox};

#[derive(Debug, Default)]
pub struct Applied {
    pub step: u8,
    pub cleared: bool,
}

pub(crate) enum Request {
    Apply(Value, oneshot::Sender<Result<Applied>>),
    Status(String, Tone, oneshot::Sender<Result<()>>),
    Visible(bool, oneshot::Sender<Result<()>>),
    Reset(oneshot::Sender<Result<()>>),
    #[cfg(target_os = "linux")]
    Retarget(String, oneshot::Sender<Result<()>>),
    Frame(oneshot::Sender<Result<Vec<u8>>>),
}

#[derive(Clone)]
pub struct Renderer(mpsc::Sender<Request>);

impl Renderer {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<Request>) {
        let (send, requests) = mpsc::channel(8);
        (Self(send), requests)
    }

    pub fn sandbox(demo: bool) -> Result<Self> {
        let (renderer, mut requests) = Self::channel();
        thread::Builder::new()
            .name("sandbox".into())
            .spawn(move || {
                let mut sandbox = Sandbox::new(demo);
                while let Some(request) = requests.blocking_recv() {
                    match request {
                        Request::Apply(cmd, reply) => {
                            let _ = reply.send(sandbox.execute(&cmd));
                        }
                        Request::Frame(reply) => {
                            let _ = reply.send(sandbox.frame());
                        }
                        Request::Status(text, tone, reply) => {
                            sandbox.ink.set_status(text, tone);
                            let _ = reply.send(Ok(()));
                        }
                        Request::Visible(_visible, reply) => {
                            let _ = reply.send(Ok(()));
                        }
                        #[cfg(target_os = "linux")]
                        Request::Retarget(_, reply) => {
                            let _ =
                                reply.send(Err(anyhow::anyhow!("Sandbox has no Wayland output")));
                        }
                        Request::Reset(reply) => {
                            sandbox = Sandbox::new(demo);
                            let _ = reply.send(Ok(()));
                        }
                    }
                }
            })?;
        Ok(renderer)
    }

    #[cfg(target_os = "linux")]
    pub async fn x11(screen: Screen, offset: (i32, i32), size: (u32, u32)) -> Result<Self> {
        use crate::{ink::Ink, x11_overlay::X11Overlay};
        use tiny_skia::Pixmap;

        let (renderer, mut requests) = Self::channel();
        let (started, ready) = oneshot::channel();
        thread::Builder::new()
            .name("x11-overlay".into())
            .spawn(move || {
                let mut overlay = match X11Overlay::open(offset, size) {
                    Ok(overlay) => overlay,
                    Err(e) => {
                        let _ = started.send(Err(e));
                        return;
                    }
                };
                if started.send(Ok(())).is_err() {
                    return;
                }
                let mut ink = Ink::new(screen.width, screen.height);
                let mut visible = true;
                let redraw = |overlay: &mut X11Overlay, ink: &Ink, visible: bool| -> Result<()> {
                    if !visible {
                        return overlay.hide();
                    }
                    let mut pixels =
                        Pixmap::new(size.0, size.1).context("Cannot allocate X11 ink buffer")?;
                    ink.paint(&mut pixels, size.0 as i32, size.1 as i32)?;
                    overlay.present(pixels.data_mut())
                };
                while let Some(request) = requests.blocking_recv() {
                    match request {
                        Request::Apply(cmd, reply) => {
                            let result = ink.apply(&cmd).and_then(|cleared| {
                                redraw(&mut overlay, &ink, visible)?;
                                Ok(Applied { cleared, step: 0 })
                            });
                            let _ = reply.send(result);
                        }
                        Request::Status(text, tone, reply) => {
                            ink.set_status(text, tone);
                            let _ = reply.send(redraw(&mut overlay, &ink, visible));
                        }
                        Request::Visible(next, reply) => {
                            let result = redraw(&mut overlay, &ink, next);
                            if result.is_ok() {
                                visible = next;
                            }
                            let _ = reply.send(result);
                        }
                        Request::Retarget(_, reply) => {
                            let _ = reply.send(Err(anyhow::anyhow!(
                                "Cannot move an X11 overlay to a Wayland output"
                            )));
                        }
                        Request::Reset(reply) => {
                            ink.reset();
                            let _ = reply.send(overlay.hide());
                        }
                        Request::Frame(reply) => {
                            let _ = reply
                                .send(Err(anyhow::anyhow!("Use X11 screen capture for frames")));
                        }
                    }
                }
            })?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("X11 overlay startup timed out")???;
        Ok(renderer)
    }

    #[cfg(target_os = "linux")]
    pub async fn wayland(screen: Screen, target: Option<OutputTarget>) -> Result<Self> {
        let (renderer, requests) = Self::channel();
        let (started, ready) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("overlay".into())
            .spawn(
                move || match crate::overlay::Overlay::open(screen, target.as_ref(), true) {
                    Ok(overlay) => {
                        if started.send(Ok(())).is_ok()
                            && let Err(e) = runtime.block_on(overlay.run(screen, requests))
                        {
                            eprintln!("[OVERLAY] {e:#}");
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                },
            )?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("Overlay startup timed out")???;
        Ok(renderer)
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn wayland(_screen: Screen, _target: Option<OutputTarget>) -> Result<Self> {
        bail!("Wayland overlay is only supported on Linux")
    }

    #[cfg(target_os = "linux")]
    pub async fn gnome_dbus(screen: Screen, rect: Option<(i32, i32, u32, u32)>) -> Result<Self> {
        let (renderer, requests) = Self::channel();
        let (started, ready) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("gnome-overlay".into())
            .spawn(move || {
                match runtime.block_on(crate::gnome_overlay::GnomeOverlay::open(screen, rect)) {
                    Ok(overlay) => {
                        if started.send(Ok(())).is_ok()
                            && let Err(e) = runtime.block_on(overlay.run(requests))
                        {
                            eprintln!("[OVERLAY] {e:#}");
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                }
            })?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("GNOME overlay startup timed out")???;
        Ok(renderer)
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn gnome_dbus(_screen: Screen, _rect: Option<(i32, i32, u32, u32)>) -> Result<Self> {
        bail!("GNOME overlay is only supported on Linux")
    }

    #[cfg(windows)]
    pub async fn windows(
        screen: Screen,
        offset: (i32, i32),
        dimensions: (u32, u32),
    ) -> Result<Self> {
        let (renderer, requests) = Self::channel();
        let (started, ready) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("overlay".into())
            .spawn(
                move || match crate::overlay::WinOverlay::open(screen, offset, dimensions) {
                    Ok(overlay) => {
                        if started.send(Ok(())).is_ok()
                            && let Err(e) = overlay.run(&runtime, requests)
                        {
                            eprintln!("[OVERLAY] {e:#}");
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                },
            )?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("Windows overlay startup timed out")???;
        Ok(renderer)
    }

    #[cfg(not(windows))]
    pub async fn windows(
        _screen: Screen,
        _offset: (i32, i32),
        _dimensions: (u32, u32),
    ) -> Result<Self> {
        bail!("Windows overlay is only supported on Windows")
    }

    async fn request<T>(
        &self,
        message: impl FnOnce(oneshot::Sender<Result<T>>) -> Request,
    ) -> Result<T> {
        timeout(Duration::from_secs(3), async {
            let (reply, wait) = oneshot::channel();
            if self.0.send(message(reply)).await.is_err() {
                bail!("Renderer unavailable");
            }
            wait.await.context("Renderer closed")?
        })
        .await
        .context("Renderer timed out")?
    }

    pub async fn apply(&self, cmd: &Value) -> Result<Applied> {
        self.request(|reply| Request::Apply(cmd.clone(), reply))
            .await
    }

    pub async fn status(&self, text: &str, tone: Tone) -> Result<()> {
        self.request(|reply| Request::Status(text.to_owned(), tone, reply))
            .await
    }

    pub async fn set_visible(&self, visible: bool) -> Result<()> {
        self.request(|reply| Request::Visible(visible, reply)).await
    }

    pub async fn frame(&self) -> Result<Vec<u8>> {
        self.request(Request::Frame).await
    }

    pub async fn retarget(&self, output: &str) -> Result<()> {
        #[cfg(target_os = "linux")]
        return self
            .request(|reply| Request::Retarget(output.to_owned(), reply))
            .await;
        #[cfg(not(target_os = "linux"))]
        bail!("Wayland output {output} is only supported on Linux")
    }

    pub async fn reset(&self) -> Result<()> {
        self.request(Request::Reset).await
    }
}
