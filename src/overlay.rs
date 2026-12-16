//! Click-through transparent annotation overlays:
//! - Linux Wayland: `wlr-layer-shell` surface with an empty input region.
//! - Windows: topmost `WS_EX_LAYERED | WS_EX_TRANSPARENT` Win32 window updated
//!   via `UpdateLayeredWindow`.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputTarget {
    Name(String),
    Rect {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
}

#[cfg(any(windows, test))]
pub(crate) const MAX_OVERLAY_PIXELS: u64 = 64 * 1024 * 1024;

#[cfg(any(windows, test))]
type OverlayMonitorRect = (String, (i32, i32, u32, u32), bool);

/// Target physical monitor rectangle and optional video crop for a Windows overlay window.
#[derive(Clone, Debug, PartialEq)]
pub struct WinOverlayTarget {
    pub device_name: Option<String>,
    pub rect: (i32, i32, u32, u32),
    pub view: Option<crate::ink::View>,
}

#[cfg(any(windows, test))]
pub(crate) fn validate_overlay_rect(rect: (i32, i32, u32, u32)) -> bool {
    let (_, _, width, height) = rect;
    width > 0
        && height > 0
        && i32::try_from(width).is_ok()
        && i32::try_from(height).is_ok()
        && u64::from(width) * u64::from(height) <= MAX_OVERLAY_PIXELS
}

/// Choose the updated physical rect for a Windows overlay after `WM_DISPLAYCHANGE`.
///
/// Matches by `device_name` first. In single-monitor mode (`allow_primary_fallback = true`),
/// falls back to the monitor containing the previous center, then primary, then first valid.
/// In multi-monitor mode (`allow_primary_fallback = false`), a missing named display returns
/// `None` so its window hides cleanly instead of colliding with another monitor's overlay.
#[cfg(any(windows, test))]
pub(crate) fn reconcile_windows_overlay_rect(
    device_name: Option<&str>,
    current_rect: (i32, i32, u32, u32),
    allow_primary_fallback: bool,
    available: &[OverlayMonitorRect],
) -> Option<(i32, i32, u32, u32)> {
    let valid: Vec<_> = available
        .iter()
        .filter(|(_, rect, _)| validate_overlay_rect(*rect))
        .collect();
    if let Some(name) = device_name
        && let Some((_, rect, _)) = valid
            .iter()
            .find(|(cand, _, _)| cand.eq_ignore_ascii_case(name))
    {
        return Some(*rect);
    }
    if device_name.is_none() || allow_primary_fallback {
        let (x, y, w, h) = current_rect;
        let cx = i64::from(x) + i64::from(w / 2);
        let cy = i64::from(y) + i64::from(h / 2);
        if let Some((_, rect, _)) = valid.iter().find(|(_, (mx, my, mw, mh), _)| {
            cx >= i64::from(*mx)
                && cy >= i64::from(*my)
                && cx < i64::from(*mx) + i64::from(*mw)
                && cy < i64::from(*my) + i64::from(*mh)
        }) {
            return Some(*rect);
        }
    }
    if allow_primary_fallback {
        valid
            .iter()
            .find(|(_, _, primary)| *primary)
            .or_else(|| valid.first())
            .map(|(_, rect, _)| *rect)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
pub use linux::{Overlay, WaylandOutputs, layer_shell_version};

#[cfg(windows)]
pub use windows_overlay::WinOverlay;

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        env,
        fs::File,
        io::{ErrorKind, Write},
        os::fd::AsFd,
        time::{Duration, Instant},
    };

    use anyhow::{Context as _, Result, anyhow, ensure};
    use tiny_skia::{Color as SkiaColor, Pixmap};
    use tokio::{
        io::unix::AsyncFd,
        sync::{mpsc, oneshot},
    };
    use wayland_client::{
        Connection, Dispatch, EventQueue, QueueHandle,
        backend::WaylandError,
        delegate_dispatch, delegate_noop,
        globals::{GlobalList, GlobalListContents, registry_queue_init},
        protocol::{
            wl_buffer::{self, WlBuffer},
            wl_compositor::WlCompositor,
            wl_output::{self, WlOutput},
            wl_region::WlRegion,
            wl_registry,
            wl_shm::{self, WlShm},
            wl_shm_pool::WlShmPool,
            wl_surface::WlSurface,
        },
    };
    use wayland_protocols::{
        wp::{
            fractional_scale::v1::client::{
                wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
                wp_fractional_scale_v1::{self, WpFractionalScaleV1},
            },
            viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
        },
        xdg::xdg_output::zv1::client::{
            zxdg_output_manager_v1::ZxdgOutputManagerV1,
            zxdg_output_v1::{self, ZxdgOutputV1},
        },
    };
    use wayland_protocols_wlr::layer_shell::v1::client::{
        zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
        zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
    };

    use super::OutputTarget;
    use crate::{
        ink::{Ink, View, pixmap_to_bgra_in_place},
        protocol::Screen,
        renderer::Request,
    };

    #[derive(Clone, Debug)]
    struct OutputInfo {
        global_name: u32,
        output: WlOutput,
        name: Option<String>,
        logical_pos: Option<(i32, i32)>,
        logical_size: Option<(u32, u32)>,
    }

    #[derive(Default)]
    pub struct WaylandOutputs {
        outputs: Vec<OutputInfo>,
    }

    struct State {
        outputs: WaylandOutputs,
        dimensions: (u32, u32),
        scale_120: u32,
        resized: bool,
        closed: bool,
    }

    impl Default for State {
        fn default() -> Self {
            Self {
                outputs: WaylandOutputs::default(),
                dimensions: (0, 0),
                scale_120: 120,
                resized: false,
                closed: false,
            }
        }
    }

    impl AsMut<WaylandOutputs> for State {
        fn as_mut(&mut self) -> &mut WaylandOutputs {
            &mut self.outputs
        }
    }

    delegate_dispatch!(State: [WlOutput: usize] => WaylandOutputs);
    delegate_dispatch!(State: [ZxdgOutputV1: usize] => WaylandOutputs);
    delegate_noop!(State: ignore WlCompositor);
    delegate_noop!(State: ignore WlSurface);
    delegate_noop!(State: ignore WlRegion);
    delegate_noop!(State: ignore WlShm);
    delegate_noop!(State: ignore WlShmPool);
    delegate_noop!(State: ignore ZwlrLayerShellV1);
    delegate_noop!(State: ignore ZxdgOutputManagerV1);
    delegate_noop!(State: ignore WpFractionalScaleManagerV1);
    delegate_noop!(State: ignore WpViewporter);
    delegate_noop!(State: ignore WpViewport);

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl<D> Dispatch<WlOutput, usize, D> for WaylandOutputs
    where
        D: Dispatch<WlOutput, usize> + AsMut<WaylandOutputs>,
    {
        fn event(
            state: &mut D,
            _: &WlOutput,
            event: wl_output::Event,
            &idx: &usize,
            _: &Connection,
            _: &QueueHandle<D>,
        ) {
            if let wl_output::Event::Name { name } = event
                && let Some(info) = state.as_mut().outputs.get_mut(idx)
            {
                info.name = Some(name);
            }
        }
    }

    impl<D> Dispatch<ZxdgOutputV1, usize, D> for WaylandOutputs
    where
        D: Dispatch<ZxdgOutputV1, usize> + AsMut<WaylandOutputs>,
    {
        fn event(
            state: &mut D,
            _: &ZxdgOutputV1,
            event: zxdg_output_v1::Event,
            &idx: &usize,
            _: &Connection,
            _: &QueueHandle<D>,
        ) {
            let Some(info) = state.as_mut().outputs.get_mut(idx) else {
                return;
            };
            match event {
                zxdg_output_v1::Event::Name { name } => {
                    if info.name.is_none() {
                        info.name = Some(name);
                    }
                }
                zxdg_output_v1::Event::LogicalPosition { x, y } => {
                    info.logical_pos = Some((x, y));
                }
                zxdg_output_v1::Event::LogicalSize { width, height } if width > 0 && height > 0 => {
                    info.logical_size = Some((width as u32, height as u32));
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WpFractionalScaleV1, ()> for State {
        fn event(
            state: &mut Self,
            _: &WpFractionalScaleV1,
            event: wp_fractional_scale_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
                && scale > 0
                && state.scale_120 != scale
            {
                state.scale_120 = scale;
                state.resized = true;
            }
        }
    }

    impl Dispatch<WlBuffer, ()> for State {
        fn event(
            _: &mut Self,
            buffer: &WlBuffer,
            event: wl_buffer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_buffer::Event::Release = event {
                buffer.destroy();
            }
        }
    }

    impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
        fn event(
            state: &mut Self,
            layer: &ZwlrLayerSurfaceV1,
            event: zwlr_layer_surface_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwlr_layer_surface_v1::Event::Configure {
                    serial,
                    width,
                    height,
                } => {
                    layer.ack_configure(serial);
                    state.resized |= state.dimensions != (width, height);
                    state.dimensions = (width, height);
                }
                zwlr_layer_surface_v1::Event::Closed => state.closed = true,
                _ => {}
            }
        }
    }

    pub(crate) fn scaled_buffer_size(logical_w: u32, logical_h: u32, scale_120: u32) -> (u32, u32) {
        if scale_120 == 0 || scale_120 == 120 {
            return (logical_w, logical_h);
        }
        let scale = f64::from(scale_120) / 120.0;
        let w = (f64::from(logical_w) * scale).round().max(1.0) as u32;
        let h = (f64::from(logical_h) * scale).round().max(1.0) as u32;
        (w, h)
    }

    type OutputSummary<'a> = (Option<&'a str>, Option<(i32, i32)>, Option<(u32, u32)>);

    fn select_output_index(outputs: &[OutputSummary<'_>], target: &OutputTarget) -> Option<usize> {
        match target {
            OutputTarget::Name(name) => outputs
                .iter()
                .position(|(n, _, _)| n.is_some_and(|candidate| candidate == name)),
            OutputTarget::Rect {
                x,
                y,
                width,
                height,
            } => outputs
                .iter()
                .position(|(_, pos, size)| {
                    *pos == Some((*x, *y)) && *size == Some((*width, *height))
                })
                .or_else(|| {
                    outputs
                        .iter()
                        .position(|(_, _, size)| *size == Some((*width, *height)))
                }),
        }
    }

    impl WaylandOutputs {
        pub fn discover<D>(
            globals: &GlobalList,
            queue: &mut EventQueue<D>,
            state: &mut D,
        ) -> Result<()>
        where
            D: Dispatch<WlOutput, usize>
                + Dispatch<ZxdgOutputV1, usize>
                + Dispatch<ZxdgOutputManagerV1, ()>
                + AsMut<Self>
                + 'static,
        {
            let q = queue.handle();
            let outputs = &mut state.as_mut().outputs;
            let xdg_output_mgr: Option<ZxdgOutputManagerV1> = globals.bind(&q, 1..=3, ()).ok();
            let mut xdg_outputs = Vec::new();
            globals.contents().with_list(|list| {
                for g in list.iter().filter(|g| g.interface == "wl_output") {
                    let version = g.version.min(4);
                    let idx = outputs.len();
                    let wl_out: WlOutput = globals.registry().bind(g.name, version, &q, idx);
                    if let Some(mgr) = &xdg_output_mgr {
                        xdg_outputs.push(mgr.get_xdg_output(&wl_out, &q, idx));
                    }
                    outputs.push(OutputInfo {
                        global_name: g.name,
                        output: wl_out,
                        name: None,
                        logical_pos: None,
                        logical_size: None,
                    });
                }
            });
            queue.roundtrip(state)?;
            for xdg in xdg_outputs {
                xdg.destroy();
            }
            Ok(())
        }

        fn find(&self, target: &OutputTarget) -> Option<&OutputInfo> {
            let summary: Vec<_> = self
                .outputs
                .iter()
                .map(|o| (o.name.as_deref(), o.logical_pos, o.logical_size))
                .collect();
            select_output_index(&summary, target).map(|idx| &self.outputs[idx])
        }

        pub fn named(&self, name: &str) -> Result<(&WlOutput, u32)> {
            self.find(&OutputTarget::Name(name.to_owned()))
                .map(|info| (&info.output, info.global_name))
                .with_context(|| format!("Output {name} missing from Wayland registry"))
        }
    }

    const FRAME_INTERVAL: Duration = Duration::from_millis(25);

    pub struct Overlay {
        conn: Connection,
        queue: EventQueue<State>,
        state: State,
        layer: ZwlrLayerSurfaceV1,
        surface: WlSurface,
        viewport: Option<WpViewport>,
        fractional: Option<WpFractionalScaleV1>,
        shm: WlShm,
        ink: Ink,
        visible: bool,
        view: Option<View>,
        next_frame: Option<Instant>,
        scratch: Option<Pixmap>,
    }

    pub fn layer_shell_version() -> Result<u32> {
        let conn = Connection::connect_to_env()?;
        let (globals, _) = registry_queue_init::<State>(&conn)?;
        globals.contents().with_list(|list| {
            list.iter()
                .find(|g| g.interface == "zwlr_layer_shell_v1")
                .map(|g| g.version)
                .context("Compositor does not advertise wlr-layer-shell")
        })
    }

    fn next_animation_deadline(previous: Option<Instant>, now: Instant, end: Instant) -> Instant {
        let step = match previous {
            Some(deadline) if deadline > now => deadline.min(now + FRAME_INTERVAL),
            Some(deadline) if deadline + FRAME_INTERVAL > now => deadline + FRAME_INTERVAL,
            _ => now + FRAME_INTERVAL,
        };
        step.min(end).max(now + Duration::from_millis(1))
    }

    // Each wl_shm frame gets a fresh file. Leave transparent blocks sparse and
    // combine adjacent ink blocks into a single write.
    fn write_animated_frame(file: &File, bgra: &[u8]) -> std::io::Result<()> {
        use std::os::unix::fs::FileExt;

        const BLANK: &[u8] = &[0; 4096];
        file.set_len(bgra.len() as u64)?;
        let mut start = None;
        for (index, block) in bgra.chunks(BLANK.len()).enumerate() {
            let offset = index * BLANK.len();
            if block != &BLANK[..block.len()] {
                start.get_or_insert(offset);
            } else if let Some(from) = start.take() {
                file.write_all_at(&bgra[from..offset], from as u64)?;
            }
        }
        if let Some(from) = start {
            file.write_all_at(&bgra[from..], from as u64)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn render_frame(
        ink: &Ink,
        scratch: &mut Option<Pixmap>,
        visible: bool,
        view: Option<View>,
        previous_deadline: Option<Instant>,
        width: u32,
        height: u32,
        now: Instant,
    ) -> Result<(File, Option<Instant>)> {
        let mut file = match env::var_os("XDG_RUNTIME_DIR") {
            Some(dir) => tempfile::tempfile_in(dir)?,
            None => tempfile::tempfile()?,
        };
        if visible && !ink.is_empty() {
            let mut pixmap = match scratch.take() {
                Some(mut existing) if existing.width() == width && existing.height() == height => {
                    existing.fill(SkiaColor::TRANSPARENT);
                    existing
                }
                _ => Pixmap::new(width, height).context("Failed to allocate overlay buffer")?,
            };
            let next_frame = if ink.typewriter_enabled() {
                ink.paint_at(&mut pixmap, width as i32, height as i32, view, now)?
                    .map(|end| next_animation_deadline(previous_deadline, now, end))
            } else {
                ink.paint_view(&mut pixmap, width as i32, height as i32, view)?;
                None
            };
            pixmap_to_bgra_in_place(&mut pixmap);
            if next_frame.is_some() {
                write_animated_frame(&file, pixmap.data())?;
                *scratch = Some(pixmap);
            } else {
                file.write_all(pixmap.data())?;
            }
            Ok((file, next_frame))
        } else {
            *scratch = None;
            // A fresh file reads as transparent ARGB without painting or copying pixels.
            file.set_len(u64::from(width) * u64::from(height) * 4)?;
            Ok((file, None))
        }
    }

    impl Overlay {
        pub fn open(
            screen: Screen,
            target: Option<&OutputTarget>,
            view: Option<View>,
            visible: bool,
            typewriter: bool,
        ) -> Result<Self> {
            let conn = Connection::connect_to_env()?;
            let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
            let q = queue.handle();
            let compositor: WlCompositor = globals.bind(&q, 1..=4, ())?;
            let shm: WlShm = globals.bind(&q, 1..=1, ())?;
            let shell: ZwlrLayerShellV1 = globals
                .bind(&q, 1..=4, ())
                .context("Missing wlr-layer-shell")?;
            let mut state = State::default();
            let output = if let Some(target) = target {
                WaylandOutputs::discover(&globals, &mut queue, &mut state)?;
                match target {
                    OutputTarget::Name(name) => Some(state.outputs.named(name)?.0),
                    OutputTarget::Rect { .. } => {
                        state.outputs.find(target).map(|info| &info.output)
                    }
                }
            } else {
                None
            };

            let surface = compositor.create_surface(&q, ());
            let region = compositor.create_region(&q, ());
            surface.set_input_region(Some(&region));
            region.destroy();

            let (viewport, fractional) = if let (Ok(vp_mgr), Ok(fs_mgr)) = (
                globals.bind::<WpViewporter, _, _>(&q, 1..=1, ()),
                globals.bind::<WpFractionalScaleManagerV1, _, _>(&q, 1..=1, ()),
            ) {
                let vp = vp_mgr.get_viewport(&surface, &q, ());
                let fs = fs_mgr.get_fractional_scale(&surface, &q, ());
                (Some(vp), Some(fs))
            } else {
                (None, None)
            };

            let layer = shell.get_layer_surface(
                &surface,
                output,
                Layer::Overlay,
                "freefall-overlay".into(),
                &q,
                (),
            );
            layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            layer.set_size(0, 0);
            surface.commit();
            queue.roundtrip(&mut state)?;
            while !state.resized && !state.closed {
                queue.blocking_dispatch(&mut state)?;
            }
            let mut overlay = Self {
                conn,
                queue,
                state,
                layer,
                surface,
                viewport,
                fractional,
                shm,
                ink: Ink::with_typewriter(screen.width, screen.height, typewriter),
                visible,
                view,
                next_frame: None,
                scratch: None,
            };
            overlay.redraw(visible)?;
            overlay.queue.roundtrip(&mut overlay.state)?;
            ensure!(!overlay.state.closed, "Compositor rejected the overlay");
            Ok(overlay)
        }

        fn redraw_ink(&mut self) -> Result<()> {
            if self.visible {
                self.redraw(true)?;
            }
            Ok(())
        }

        fn redraw(&mut self, visible: bool) -> Result<()> {
            let (logical_w, logical_h) = self.state.dimensions;
            ensure!(
                logical_w > 0
                    && logical_h > 0
                    && u64::from(logical_w) * u64::from(logical_h) <= 64 * 1024 * 1024,
                "Invalid overlay dimensions"
            );
            let (buf_w, buf_h) = if let Some(viewport) = &self.viewport {
                viewport.set_destination(logical_w as i32, logical_h as i32);
                scaled_buffer_size(logical_w, logical_h, self.state.scale_120)
            } else {
                (logical_w, logical_h)
            };
            ensure!(
                buf_w > 0 && buf_h > 0 && u64::from(buf_w) * u64::from(buf_h) <= 64 * 1024 * 1024,
                "Invalid scaled overlay dimensions"
            );
            let (w, h) = (buf_w as i32, buf_h as i32);
            let (file, next_frame) = render_frame(
                &self.ink,
                &mut self.scratch,
                visible,
                self.view,
                self.next_frame,
                buf_w,
                buf_h,
                Instant::now(),
            )?;
            let stride = w * 4;
            let q = self.queue.handle();
            let pool = self.shm.create_pool(file.as_fd(), stride * h, &q, ());
            let buffer = pool.create_buffer(0, w, h, stride, wl_shm::Format::Argb8888, &q, ());
            pool.destroy();
            self.surface.attach(Some(&buffer), 0, 0);
            self.surface
                .damage(0, 0, logical_w as i32, logical_h as i32);
            self.surface.commit();
            self.queue.flush()?;
            self.visible = visible;
            self.next_frame = next_frame;
            self.state.resized = false;
            Ok(())
        }

        pub async fn run(
            mut self,
            screen: Screen,
            mut requests: mpsc::Receiver<Request>,
        ) -> Result<()> {
            // Keep the command queue across surfaces so every renderer clone follows the switch.
            while let Some((name, reply)) = self.serve(&mut requests).await? {
                match Self::open(
                    screen,
                    Some(&OutputTarget::Name(name)),
                    self.view,
                    self.visible,
                    self.ink.typewriter_enabled(),
                ) {
                    Ok(next) => {
                        self = next;
                        let _ = reply.send(Ok(()));
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        break;
                    }
                }
            }
            Ok(())
        }

        async fn serve(
            &mut self,
            requests: &mut mpsc::Receiver<Request>,
        ) -> Result<Option<(String, oneshot::Sender<Result<()>>)>> {
            let fd = self.conn.as_fd().try_clone_to_owned()?;
            // SAFETY: AsyncFd exclusively owns this duplicate for the entire registration.
            let socket = unsafe { AsyncFd::register(fd)? };
            let next = loop {
                self.queue.dispatch_pending(&mut self.state)?;
                ensure!(!self.state.closed, "Overlay closed by the compositor");
                if self.state.resized {
                    self.redraw(self.visible)?;
                }
                self.queue.flush()?;
                let Some(read) = self.queue.prepare_read() else {
                    continue;
                };
                let next_frame = self
                    .next_frame
                    .filter(|_| self.visible && self.ink.typewriter_enabled());
                tokio::select! {
                    _ = async { tokio::time::sleep_until(next_frame.unwrap().into()).await }, if next_frame.is_some() => {
                        drop(read);
                        self.redraw_ink()?;
                    }
                    ready = socket.readable() => {
                        let mut ready = ready?;
                        match read.read() {
                            // libwayland can report success on EAGAIN or consume only internal events.
                            Ok(0) if rustix::io::ioctl_fionread(socket.get_ref())? == 0 => ready.clear_ready(),
                            Ok(_) => {}
                            Err(WaylandError::Io(e)) if e.kind()==ErrorKind::WouldBlock => ready.clear_ready(),
                            Err(e) => return Err(e.into()),
                        }
                    }
                    request = requests.recv() => {
                        drop(read);
                        match request {
                            None => break None,
                            Some(Request::Retarget(name,reply)) => break Some((name,reply)),
                            Some(Request::Typewriter(enabled, reply)) => {
                                self.ink.set_typewriter(enabled);
                                let result = if !enabled && self.next_frame.take().is_some() {
                                    self.scratch = None;
                                    self.redraw_ink()
                                } else {
                                    Ok(())
                                };
                                let _ = reply.send(result);
                            }
                            Some(Request::Visible(visible,reply)) => {
                                let result = if self.visible == visible { Ok(()) } else { self.redraw(visible) };
                                let _ = reply.send(result);
                            }
                            Some(Request::Apply(cmd,reply)) => {
                                let result = self.ink.apply(&cmd).and_then(|cleared| self.redraw_ink().map(|_| crate::renderer::Applied { cleared, step: 0 }));
                                let _ = reply.send(result);
                            }
                            Some(Request::Status(text,tone,reply)) => {
                                self.ink.set_status(text,tone);
                                let _ = reply.send(self.redraw_ink());
                            }
                            Some(Request::Reset(reply)) => {
                                self.ink.reset();
                                self.next_frame = None;
                                self.scratch = None;
                                let was_visible = self.visible;
                                self.visible = true;
                                let result = if was_visible {
                                    self.redraw(true)
                                } else {
                                    Ok(())
                                };
                                let _ = reply.send(result);
                            }
                            Some(Request::Frame(reply)) => {
                                let _ = reply.send(Err(anyhow!("Use grim or PipeWire for Wayland capture")));
                            }
                        }
                    }
                }
            };
            if let Some(fs) = self.fractional.take() {
                fs.destroy();
            }
            if let Some(vp) = self.viewport.take() {
                vp.destroy();
            }
            self.layer.destroy();
            self.surface.destroy();
            if next.is_some() {
                self.queue.roundtrip(&mut self.state)?;
            } else {
                self.queue.flush()?;
            }
            Ok(next)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn output_matching_handles_name_exact_rect_and_size_fallback() {
            let outputs = [
                (Some("DP-1"), Some((0, 0)), Some((1920, 1080))),
                (Some("DP-2"), Some((1920, 0)), Some((2560, 1440))),
            ];
            assert_eq!(
                select_output_index(&outputs, &OutputTarget::Name("DP-2".into())),
                Some(1)
            );
            assert_eq!(
                select_output_index(
                    &outputs,
                    &OutputTarget::Rect {
                        x: 1920,
                        y: 0,
                        width: 2560,
                        height: 1440
                    }
                ),
                Some(1)
            );
            assert_eq!(
                select_output_index(
                    &outputs,
                    &OutputTarget::Rect {
                        x: 100,
                        y: 100,
                        width: 2560,
                        height: 1440
                    }
                ),
                Some(1)
            );
            assert_eq!(
                select_output_index(&outputs, &OutputTarget::Name("HDMI-1".into())),
                None
            );
        }

        #[test]
        fn fractional_scale_computes_physical_buffer_size() {
            assert_eq!(scaled_buffer_size(1920, 1080, 120), (1920, 1080));
            assert_eq!(scaled_buffer_size(1920, 1080, 150), (2400, 1350));
            assert_eq!(scaled_buffer_size(1920, 1080, 180), (2880, 1620));
            assert_eq!(scaled_buffer_size(1920, 1080, 240), (3840, 2160));
        }

        #[test]
        fn hidden_or_empty_frame_file_is_transparent() -> Result<()> {
            use std::io::{Read, Seek, SeekFrom};

            let read_all = |mut file: File| -> Result<Vec<u8>> {
                file.seek(SeekFrom::Start(0))?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                Ok(bytes)
            };

            let now = Instant::now();
            let mut scratch = None;
            let mut ink = Ink::new(64, 32);
            let (file, next) = render_frame(&ink, &mut scratch, true, None, None, 64, 32, now)?;
            assert!(next.is_none() && scratch.is_none());
            let empty = read_all(file)?;
            assert_eq!(empty.len(), 64 * 32 * 4);
            assert!(empty.iter().all(|&b| b == 0));

            ink.apply(&serde_json::json!({
                "type": "computer.ink",
                "tool": "pen",
                "color": "cyan",
                "size": 6,
                "points": ["8,8", "56,24"]
            }))?;
            let (file, next) = render_frame(&ink, &mut scratch, false, None, None, 64, 32, now)?;
            assert!(next.is_none() && scratch.is_none());
            let hidden = read_all(file)?;
            assert_eq!(hidden.len(), 64 * 32 * 4);
            assert!(hidden.iter().all(|&b| b == 0));

            let (file, next) = render_frame(&ink, &mut scratch, true, None, None, 64, 32, now)?;
            assert!(next.is_none() && scratch.is_none());
            let shown = read_all(file)?;
            assert_eq!(shown.len(), 64 * 32 * 4);
            assert!(shown.iter().any(|&b| b != 0));
            Ok(())
        }

        #[test]
        fn next_animation_deadline_paces_frames_and_clamps_to_settle() {
            let t0 = Instant::now();
            let end = t0 + Duration::from_millis(200);
            let first = next_animation_deadline(None, t0, end);
            assert_eq!(first, t0 + FRAME_INTERVAL);

            // Drift-free stepping when waking slightly after deadline.
            let second =
                next_animation_deadline(Some(first), first + Duration::from_millis(2), end);
            assert_eq!(second, first + FRAME_INTERVAL);

            // Long stall skips missed frames instead of bursting.
            let stalled = t0 + Duration::from_millis(120);
            assert_eq!(
                next_animation_deadline(Some(first), stalled, end),
                stalled + FRAME_INTERVAL
            );

            // Final tick clamps to exact settle instant, with a 1ms minimum floor.
            let near = end - Duration::from_millis(10);
            assert_eq!(next_animation_deadline(None, near, end), end);
            let tiny = end - Duration::from_micros(200);
            assert_eq!(
                next_animation_deadline(None, tiny, end),
                tiny + Duration::from_millis(1)
            );
        }

        #[test]
        fn sparse_animation_preserves_empty_gaps_and_partial_final_blocks() -> Result<()> {
            use std::io::Read;
            let mut frame = vec![0; 6 * 4096 + 12];
            for index in [4096, 3 * 4096 - 1, 4 * 4096, frame.len() - 1] {
                frame[index] = 0xff;
            }
            let mut file = tempfile::tempfile()?;
            write_animated_frame(&file, &frame)?;
            let mut actual = Vec::new();
            file.read_to_end(&mut actual)?;
            assert_eq!(actual, frame);
            Ok(())
        }

        #[test]
        fn typewriter_render_frame_stops_when_disabled_hidden_or_settled() -> Result<()> {
            use std::io::{Read, Seek, SeekFrom};

            let read_all = |mut file: File| -> Result<Vec<u8>> {
                file.seek(SeekFrom::Start(0))?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                Ok(bytes)
            };

            let t0 = Instant::now();
            let mut scratch = None;
            let mut ink = Ink::with_typewriter(320, 120, true);
            ink.apply_at(
                &serde_json::json!({
                    "type": "computer.ink",
                    "tool": "text1",
                    "color": "cyan",
                    "size": 24,
                    "points": [[40, 20]],
                    "text": "Hello typewriter"
                }),
                t0,
            )?;

            // Enabled + visible schedules a timer and reuses scratch while animating.
            let (_, active_next) =
                render_frame(&ink, &mut scratch, true, None, None, 320, 120, t0)?;
            assert!(active_next.is_some() && scratch.is_some());

            // Partial erasure during reveal persists across hide/show and settling.
            assert!(ink.apply_at(
                &serde_json::json!({
                    "type": "computer.ink",
                    "tool": "eraser",
                    "size": 20,
                    "points": [[60, 40]]
                }),
                t0 + Duration::from_millis(20)
            )?);

            // Hiding cancels the timer, drops scratch, and emits a fully transparent buffer.
            let (hidden_file, hidden_next) = render_frame(
                &ink,
                &mut scratch,
                false,
                None,
                active_next,
                320,
                120,
                t0 + Duration::from_millis(25),
            )?;
            assert!(hidden_next.is_none() && scratch.is_none());
            assert!(read_all(hidden_file)?.iter().all(|&b| b == 0));

            // Restoring mid-reveal resumes with the erased pixel still clear.
            let (resumed_file, resumed_next) = render_frame(
                &ink,
                &mut scratch,
                true,
                None,
                None,
                320,
                120,
                t0 + Duration::from_millis(40),
            )?;
            assert!(resumed_next.is_some());
            let resumed = read_all(resumed_file)?;
            let idx = (40 * 320 + 60) * 4;
            assert_eq!(resumed[idx + 3], 0);

            // Settled frame drops timer and scratch and keeps the erased pixel transparent.
            let (settled_file, settled_next) = render_frame(
                &ink,
                &mut scratch,
                true,
                None,
                resumed_next,
                320,
                120,
                t0 + Duration::from_secs(5),
            )?;
            assert!(settled_next.is_none() && scratch.is_none());
            let settled = read_all(settled_file)?;
            assert_eq!(settled[idx + 3], 0);
            assert!(settled.iter().any(|&b| b != 0));
            Ok(())
        }
    }
}

#[cfg(windows)]
mod windows_overlay {
    use std::{
        mem::{size_of, zeroed},
        ptr,
        sync::mpsc as std_mpsc,
    };

    use anyhow::{Context as _, Result, anyhow, ensure};
    use tiny_skia::Pixmap;
    use tokio::{runtime::Handle, sync::mpsc};
    use windows_sys::Win32::{
        Foundation::{
            ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM,
        },
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
            CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
            ReleaseDC, SelectObject,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
            HTTRANSPARENT, HWND_TOPMOST, MSG, PM_REMOVE, PeekMessageW, PostMessageW,
            PostQuitMessage, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_HIDEWINDOW,
            SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos, ShowWindow, TranslateMessage, ULW_ALPHA,
            UpdateLayeredWindow, WM_APP, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED,
            WM_NCHITTEST, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    };

    use super::{WinOverlayTarget, reconcile_windows_overlay_rect, validate_overlay_rect};
    use crate::{
        ink::{Ink, View, pixmap_to_bgra_in_place},
        protocol::Screen,
        renderer::Request,
    };

    const WM_FREEFALL_REQUEST: u32 = WM_APP + 1;
    const WM_FREEFALL_DISPLAY_CHANGE: u32 = WM_APP + 2;

    fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_NCHITTEST => HTTRANSPARENT as LRESULT,
            WM_DISPLAYCHANGE | WM_DPICHANGED => {
                unsafe {
                    let _ = PostMessageW(hwnd, WM_FREEFALL_DISPLAY_CHANGE, 0, 0);
                }
                0
            }
            WM_CLOSE => {
                unsafe {
                    DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                unsafe {
                    PostQuitMessage(0);
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    pub struct WinOverlay {
        hwnd: HWND,
        device_name: Option<String>,
        offset: (i32, i32),
        dimensions: (u32, u32),
        view: Option<View>,
        ink: Ink,
        visible: bool,
        display_available: bool,
    }

    impl WinOverlay {
        pub fn open(screen: Screen, target: WinOverlayTarget) -> Result<Self> {
            let (x, y, width, height) = target.rect;
            ensure!(
                validate_overlay_rect(target.rect),
                "Invalid Windows overlay dimensions"
            );
            let class_name = wide_null("FreefallOverlayWindow");
            let title = wide_null("freefall-overlay");
            let hwnd = unsafe {
                let hinstance = GetModuleHandleW(ptr::null());
                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinstance,
                    lpszClassName: class_name.as_ptr(),
                    ..zeroed()
                };
                if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                    return Err(anyhow!(
                        "RegisterClassExW failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                let ex_style = WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE;
                let hwnd = CreateWindowExW(
                    ex_style,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    x,
                    y,
                    width as i32,
                    height as i32,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinstance,
                    ptr::null(),
                );
                if hwnd.is_null() {
                    return Err(anyhow!(
                        "CreateWindowExW failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    x,
                    y,
                    width as i32,
                    height as i32,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                hwnd
            };
            let mut overlay = Self {
                hwnd,
                device_name: target.device_name,
                offset: (x, y),
                dimensions: (width, height),
                view: target.view,
                ink: Ink::new(screen.width, screen.height),
                visible: true,
                display_available: true,
            };
            overlay.redraw()?;
            Ok(overlay)
        }

        fn handle_display_change(&mut self) {
            let available: Vec<_> = match crate::backend::capture::Monitor::list_windows_sync() {
                Ok(list) => list
                    .into_iter()
                    .map(|m| (m.device_name, m.rect, m.is_primary))
                    .collect(),
                Err(e) => {
                    eprintln!("[OVERLAY] Display change probe failed: {e:#}");
                    Vec::new()
                }
            };
            let current_rect = (
                self.offset.0,
                self.offset.1,
                self.dimensions.0,
                self.dimensions.1,
            );
            let allow_primary_fallback = self.view.is_none();
            match reconcile_windows_overlay_rect(
                self.device_name.as_deref(),
                current_rect,
                allow_primary_fallback,
                &available,
            ) {
                Some((x, y, width, height)) => {
                    self.offset = (x, y);
                    self.dimensions = (width, height);
                    self.display_available = true;
                    let flags = SWP_NOACTIVATE
                        | if self.visible {
                            SWP_SHOWWINDOW
                        } else {
                            SWP_HIDEWINDOW
                        };
                    unsafe {
                        SetWindowPos(
                            self.hwnd,
                            HWND_TOPMOST,
                            x,
                            y,
                            width as i32,
                            height as i32,
                            flags,
                        );
                    }
                    if self.visible
                        && let Err(e) = self.redraw()
                    {
                        eprintln!("[OVERLAY] Redraw after display change failed: {e:#}");
                    }
                }
                None => {
                    self.display_available = false;
                    unsafe {
                        ShowWindow(self.hwnd, SW_HIDE);
                    }
                }
            }
        }

        fn redraw_ink(&mut self) -> Result<()> {
            if self.visible && self.display_available {
                self.redraw()?;
            }
            Ok(())
        }

        fn set_visible(&mut self, visible: bool) -> Result<()> {
            if self.visible == visible {
                return Ok(());
            }
            self.visible = visible;
            if !self.display_available {
                unsafe {
                    ShowWindow(self.hwnd, SW_HIDE);
                }
                return Ok(());
            }
            if visible {
                self.redraw()?;
                unsafe {
                    ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                }
            } else {
                unsafe {
                    ShowWindow(self.hwnd, SW_HIDE);
                }
            }
            Ok(())
        }

        fn redraw(&mut self) -> Result<()> {
            let rect = (
                self.offset.0,
                self.offset.1,
                self.dimensions.0,
                self.dimensions.1,
            );
            if !self.display_available || !validate_overlay_rect(rect) {
                return Ok(());
            }
            let (width, height) = self.dimensions;
            let (w, h) = (width as i32, height as i32);
            let mut pixmap =
                Pixmap::new(width, height).context("Failed to allocate overlay buffer")?;
            if !self.ink.is_empty() {
                self.ink.paint_view(&mut pixmap, w, h, self.view)?;
                pixmap_to_bgra_in_place(&mut pixmap);
            }
            let bgra = pixmap.data();

            unsafe {
                let screen_dc = GetDC(ptr::null_mut());
                if screen_dc.is_null() {
                    return Err(anyhow!("GetDC failed"));
                }
                let mem_dc = CreateCompatibleDC(screen_dc);
                if mem_dc.is_null() {
                    ReleaseDC(ptr::null_mut(), screen_dc);
                    return Err(anyhow!("CreateCompatibleDC failed"));
                }
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: w,
                        // Negative height requests a top-down DIB matching pixmap row order.
                        biHeight: -h,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB,
                        ..zeroed()
                    },
                    bmiColors: [zeroed()],
                };
                let mut bits: *mut core::ffi::c_void = ptr::null_mut();
                let dib =
                    CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
                if dib.is_null() || bits.is_null() {
                    DeleteDC(mem_dc);
                    ReleaseDC(ptr::null_mut(), screen_dc);
                    return Err(anyhow!("CreateDIBSection failed"));
                }
                ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
                let prev = SelectObject(mem_dc, dib);
                let pt_dst = POINT {
                    x: self.offset.0,
                    y: self.offset.1,
                };
                let size = SIZE { cx: w, cy: h };
                let pt_src = POINT { x: 0, y: 0 };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let ok = UpdateLayeredWindow(
                    self.hwnd, screen_dc, &pt_dst, &size, mem_dc, &pt_src, 0, &blend, ULW_ALPHA,
                );
                let err = if ok == 0 {
                    Some(std::io::Error::last_os_error())
                } else {
                    None
                };
                SelectObject(mem_dc, prev);
                DeleteObject(dib);
                DeleteDC(mem_dc);
                ReleaseDC(ptr::null_mut(), screen_dc);
                if let Some(err) = err {
                    return Err(anyhow!("UpdateLayeredWindow failed: {err}"));
                }
            }
            Ok(())
        }

        pub fn run(
            mut self,
            runtime: &Handle,
            mut requests: mpsc::Receiver<Request>,
        ) -> Result<()> {
            let (tx, rx) = std_mpsc::channel::<Request>();
            let hwnd_addr = self.hwnd as usize;
            runtime.spawn(async move {
                while let Some(req) = requests.recv().await {
                    if tx.send(req).is_err() {
                        break;
                    }
                    unsafe {
                        let _ = PostMessageW(hwnd_addr as HWND, WM_FREEFALL_REQUEST, 0, 0);
                    }
                }
                unsafe {
                    let _ = PostMessageW(hwnd_addr as HWND, WM_CLOSE, 0, 0);
                }
            });

            unsafe {
                let mut msg: MSG = zeroed();
                loop {
                    let status = GetMessageW(&mut msg, ptr::null_mut(), 0, 0);
                    if status <= 0 {
                        break;
                    }
                    if msg.message == WM_FREEFALL_DISPLAY_CHANGE {
                        let mut extra: MSG = zeroed();
                        while PeekMessageW(
                            &mut extra,
                            self.hwnd,
                            WM_FREEFALL_DISPLAY_CHANGE,
                            WM_FREEFALL_DISPLAY_CHANGE,
                            PM_REMOVE,
                        ) != 0
                        {}
                        self.handle_display_change();
                        continue;
                    }
                    if msg.message == WM_FREEFALL_REQUEST {
                        while let Ok(request) = rx.try_recv() {
                            match request {
                                Request::Apply(cmd, reply) => {
                                    let result = self.ink.apply(&cmd).and_then(|cleared| {
                                        self.redraw_ink()
                                            .map(|_| crate::renderer::Applied { cleared, step: 0 })
                                    });
                                    let _ = reply.send(result);
                                }
                                Request::Status(text, tone, reply) => {
                                    self.ink.set_status(text, tone);
                                    let _ = reply.send(self.redraw_ink());
                                }
                                Request::Visible(visible, reply) => {
                                    let _ = reply.send(self.set_visible(visible));
                                }
                                Request::Reset(reply) => {
                                    self.ink.reset();
                                    let was_visible = self.visible;
                                    self.visible = true;
                                    let result = if self.display_available {
                                        let r = self.redraw();
                                        if r.is_ok() && !was_visible {
                                            ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                                        }
                                        r
                                    } else {
                                        Ok(())
                                    };
                                    let _ = reply.send(result);
                                }
                                Request::Frame(reply) => {
                                    let _ =
                                        reply.send(Err(anyhow!("Use xcap for Windows capture")));
                                }
                            }
                        }
                        continue;
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod windows_overlay_tests {
    use super::*;

    #[test]
    fn overlay_rect_validation_rejects_empty_and_oversized_rects() {
        assert!(validate_overlay_rect((0, 0, 1920, 1080)));
        assert!(validate_overlay_rect((-1920, -1080, 3840, 2160)));
        assert!(!validate_overlay_rect((0, 0, 0, 1080)));
        assert!(!validate_overlay_rect((0, 0, 1920, 0)));
        assert!(!validate_overlay_rect((0, 0, 16_384, 16_384)));
        assert!(!validate_overlay_rect((0, 0, u32::MAX, 1)));
    }

    #[test]
    fn display_change_reconciliation_tracks_device_resize_move_disconnect_and_reconnect() {
        let monitors = vec![
            (r"\\.\DISPLAY1".to_owned(), (0, 0, 2560, 1440), true),
            (r"\\.\DISPLAY2".to_owned(), (-1920, 180, 1920, 1080), false),
        ];

        // Exact device match tracks moved + resized monitor.
        let moved = vec![
            (r"\\.\DISPLAY1".to_owned(), (0, 0, 2560, 1440), true),
            (r"\\.\DISPLAY2".to_owned(), (-2560, 0, 2560, 1440), false),
        ];
        assert_eq!(
            reconcile_windows_overlay_rect(
                Some(r"\\.\DISPLAY2"),
                (-1920, 180, 1920, 1080),
                true,
                &moved,
            ),
            Some((-2560, 0, 2560, 1440))
        );

        // Single-monitor mode falls back to primary if the selected display disconnects.
        let primary_only = vec![(r"\\.\DISPLAY1".to_owned(), (0, 0, 2560, 1440), true)];
        assert_eq!(
            reconcile_windows_overlay_rect(
                Some(r"\\.\DISPLAY2"),
                (-1920, 180, 1920, 1080),
                true,
                &primary_only,
            ),
            Some((0, 0, 2560, 1440))
        );

        // Multi-monitor mode hides the disconnected monitor instead of colliding with primary.
        assert_eq!(
            reconcile_windows_overlay_rect(
                Some(r"\\.\DISPLAY2"),
                (-1920, 180, 1920, 1080),
                false,
                &primary_only,
            ),
            None
        );

        // Reconnect restores the multi-monitor overlay cleanly.
        assert_eq!(
            reconcile_windows_overlay_rect(
                Some(r"\\.\DISPLAY2"),
                (-1920, 180, 1920, 1080),
                false,
                &monitors,
            ),
            Some((-1920, 180, 1920, 1080))
        );

        // Transient invalid 0x0 monitor dimensions during sleep/RDP switch return None safely.
        let transient_zero = vec![(r"\\.\DISPLAY1".to_owned(), (0, 0, 0, 0), true)];
        assert_eq!(
            reconcile_windows_overlay_rect(
                Some(r"\\.\DISPLAY1"),
                (0, 0, 2560, 1440),
                true,
                &transient_zero,
            ),
            None
        );
    }
}
