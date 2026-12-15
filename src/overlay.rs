//! A transparent wlr-layer-shell surface with an empty input region.
use std::{
    env,
    io::{ErrorKind, Write},
    os::fd::AsFd,
};

use anyhow::{Context as _, Result, anyhow, ensure};
use cairo::{Context, Format, ImageSurface};
use tokio::{io::unix::AsyncFd, sync::mpsc};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle,
    backend::WaylandError,
    delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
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
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::{ink::Ink, protocol::Screen, renderer::Request};

#[derive(Default)]
struct State {
    outputs: Vec<(String, WlOutput)>,
    dimensions: (u32, u32),
    resized: bool,
    closed: bool,
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore ZwlrLayerShellV1);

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

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.outputs.push((name, output.clone()));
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

pub struct Overlay {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    layer: ZwlrLayerSurfaceV1,
    surface: WlSurface,
    shm: WlShm,
    ink: Ink,
}

pub(crate) fn layer_shell_version() -> Result<u32> {
    let conn = Connection::connect_to_env()?;
    let (globals, _) = registry_queue_init::<State>(&conn)?;
    globals.contents().with_list(|list| {
        list.iter()
            .find(|g| g.interface == "zwlr_layer_shell_v1")
            .map(|g| g.version)
            .context("Compositor does not advertise wlr-layer-shell")
    })
}

impl Overlay {
    pub fn open(screen: Screen, name: Option<&str>) -> Result<Self> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let q = queue.handle();
        let compositor: WlCompositor = globals.bind(&q, 1..=4, ())?;
        let shm: WlShm = globals.bind(&q, 1..=1, ())?;
        let shell: ZwlrLayerShellV1 = globals
            .bind(&q, 1..=4, ())
            .context("Missing wlr-layer-shell")?;
        let mut state = State::default();
        let output = if let Some(name) = name {
            for g in globals.contents().clone_list() {
                if g.interface == "wl_output" && g.version >= 4 {
                    globals.registry().bind::<WlOutput, _, _>(g.name, 4, &q, ());
                }
            }
            queue.roundtrip(&mut state)?;
            Some(
                &state
                    .outputs
                    .iter()
                    .find(|(n, _)| n == name)
                    .with_context(|| format!("Output {name} missing from Wayland registry"))?
                    .1,
            )
        } else {
            None
        };
        let surface = compositor.create_surface(&q, ());
        let region = compositor.create_region(&q, ());
        surface.set_input_region(Some(&region));
        region.destroy();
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
            shm,
            ink: Ink::new(screen.width, screen.height),
        };
        overlay.redraw()?;
        overlay.queue.roundtrip(&mut overlay.state)?;
        ensure!(!overlay.state.closed, "Compositor rejected the overlay");
        Ok(overlay)
    }

    fn redraw(&mut self) -> Result<()> {
        let (width, height) = self.state.dimensions;
        ensure!(
            width > 0 && height > 0 && u64::from(width) * u64::from(height) <= 64 * 1024 * 1024,
            "Invalid overlay dimensions"
        );
        let (w, h) = (width as i32, height as i32);
        let image = ImageSurface::create(Format::ARgb32, w, h)?;
        let stride = image.stride();
        self.ink.paint(&Context::new(&image)?, w, h)?;
        let data = image.take_data()?;
        let mut file = match env::var_os("XDG_RUNTIME_DIR") {
            Some(dir) => tempfile::tempfile_in(dir)?,
            None => tempfile::tempfile()?,
        };
        file.write_all(&data)?;
        let q = self.queue.handle();
        let pool = self
            .shm
            .create_pool(file.as_fd(), data.len() as i32, &q, ());
        let buffer = pool.create_buffer(0, w, h, stride, wl_shm::Format::Argb8888, &q, ());
        pool.destroy();
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface.damage(0, 0, w, h);
        self.surface.commit();
        self.queue.flush()?;
        self.state.resized = false;
        Ok(())
    }

    pub async fn run(mut self, mut requests: mpsc::Receiver<Request>) -> Result<()> {
        let fd = self.conn.as_fd().try_clone_to_owned()?;
        // SAFETY: AsyncFd exclusively owns this duplicate for the entire registration.
        let socket = unsafe { AsyncFd::register(fd)? };
        loop {
            self.queue.dispatch_pending(&mut self.state)?;
            ensure!(!self.state.closed, "Overlay closed by the compositor");
            if self.state.resized {
                self.redraw()?;
            }
            self.queue.flush()?;
            let Some(read) = self.queue.prepare_read() else {
                continue;
            };
            tokio::select! {
                ready = socket.readable() => {
                    let mut ready = ready?;
                    match read.read() {
                        Ok(_) => {}
                        Err(WaylandError::Io(e)) if e.kind()==ErrorKind::WouldBlock => ready.clear_ready(),
                        Err(e) => return Err(e.into()),
                    }
                }
                request = requests.recv() => {
                    drop(read);
                    match request {
                        None => break,
                        Some(Request::Apply(cmd,reply)) => {
                            let result = self.ink.apply(&cmd).and_then(|_|self.redraw()).map(|_|0);
                            let _ = reply.send(result);
                        }
                        Some(Request::Status(text,tone,reply)) => {
                            self.ink.set_status(text,tone);
                            let _ = reply.send(self.redraw());
                        }
                        Some(Request::Reset(reply)) => {
                            self.ink.reset();
                            let _ = reply.send(self.redraw());
                        }
                        Some(Request::Frame(reply)) => {
                            let _ = reply.send(Err(anyhow!("Use grim for Wayland capture")));
                        }
                    }
                }
            }
        }
        self.layer.destroy();
        self.surface.destroy();
        self.queue.flush()?;
        Ok(())
    }
}
