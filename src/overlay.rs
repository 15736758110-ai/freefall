//! Click-through transparent annotation overlays:
//! - Linux Wayland: `wlr-layer-shell` surface with an empty input region.
//! - Windows: topmost `WS_EX_LAYERED | WS_EX_TRANSPARENT` Win32 window updated
//!   via `UpdateLayeredWindow`.

#[cfg(target_os = "linux")]
pub use linux::{Overlay, layer_shell_version};

#[cfg(windows)]
pub use windows_overlay::WinOverlay;

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        env,
        io::{ErrorKind, Write},
        os::fd::AsFd,
    };

    use anyhow::{Context as _, Result, anyhow, ensure};
    use tiny_skia::Pixmap;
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

    use crate::{
        ink::{Ink, pixmap_to_bgra},
        protocol::Screen,
        renderer::Request,
    };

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
            let mut pixmap =
                Pixmap::new(width, height).context("Failed to allocate overlay buffer")?;
            self.ink.paint(&mut pixmap, w, h)?;
            let data = pixmap_to_bgra(&pixmap);
            let stride = w * 4;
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
            HTTRANSPARENT, HWND_TOPMOST, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
            SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetWindowPos, ShowWindow,
            TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WM_APP, WM_CLOSE, WM_DESTROY,
            WM_NCHITTEST, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    };

    use crate::{
        ink::{Ink, pixmap_to_bgra},
        protocol::Screen,
        renderer::Request,
    };

    const WM_FREEFALL_REQUEST: u32 = WM_APP + 1;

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
        offset: (i32, i32),
        dimensions: (u32, u32),
        ink: Ink,
    }

    impl WinOverlay {
        pub fn open(screen: Screen, offset: (i32, i32), dimensions: (u32, u32)) -> Result<Self> {
            let (width, height) = dimensions;
            ensure!(
                width > 0 && height > 0 && u64::from(width) * u64::from(height) <= 64 * 1024 * 1024,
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
                    offset.0,
                    offset.1,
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
                    offset.0,
                    offset.1,
                    width as i32,
                    height as i32,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                hwnd
            };
            let mut overlay = Self {
                hwnd,
                offset,
                dimensions,
                ink: Ink::new(screen.width, screen.height),
            };
            overlay.redraw()?;
            Ok(overlay)
        }

        fn redraw(&mut self) -> Result<()> {
            let (width, height) = self.dimensions;
            let (w, h) = (width as i32, height as i32);
            let mut pixmap =
                Pixmap::new(width, height).context("Failed to allocate overlay buffer")?;
            self.ink.paint(&mut pixmap, w, h)?;
            let bgra = pixmap_to_bgra(&pixmap);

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
                    if msg.message == WM_FREEFALL_REQUEST {
                        while let Ok(request) = rx.try_recv() {
                            match request {
                                Request::Apply(cmd, reply) => {
                                    let result =
                                        self.ink.apply(&cmd).and_then(|_| self.redraw()).map(|_| 0);
                                    let _ = reply.send(result);
                                }
                                Request::Status(text, tone, reply) => {
                                    self.ink.set_status(text, tone);
                                    let _ = reply.send(self.redraw());
                                }
                                Request::Reset(reply) => {
                                    self.ink.reset();
                                    let _ = reply.send(self.redraw());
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
