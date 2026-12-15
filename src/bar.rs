//! Native floating desktop control bar (`--bar`) driven by `eframe` / `egui`.
//! Drives Freefall's native Rust WebRTC pipeline and Wayland click-through overlay
//! directly, without requiring Chrome.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Frame, Key, Layout, Margin, Pos2, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Vec2, ViewportBuilder, ViewportCommand,
};
use serde_json::json;
use tokio::{runtime::Handle, sync::mpsc};
use tokio_util::sync::CancellationToken;

use crate::{
    backend::Backend,
    brand, demo,
    ink::Tone,
    options::{BarTheme, Mode, Options},
    protocol::{Screen, Trace},
    renderer::Renderer,
    session::{ConnectionState, ControlCommand, SessionEvent},
};

pub const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(800);
const BAR_WIDTH: f32 = 560.0;
const BAR_HEIGHT_INITIAL: f32 = 163.0;
const LOG_HEIGHT: f32 = 132.0;

/// Detects two Escape presses within a short window (`Esc Esc` emergency stop).
#[derive(Clone, Debug)]
pub struct DoubleEscape {
    last_press: Option<Instant>,
    window: Duration,
}

impl Default for DoubleEscape {
    fn default() -> Self {
        Self::new()
    }
}

impl DoubleEscape {
    pub fn new() -> Self {
        Self::with_window(DOUBLE_ESCAPE_WINDOW)
    }

    pub fn with_window(window: Duration) -> Self {
        Self {
            last_press: None,
            window,
        }
    }

    /// Record an Escape press at `now`. Returns `true` when triggered by a second
    /// press within the window, resetting the detector.
    pub fn record(&mut self, now: Instant) -> bool {
        if let Some(prev) = self.last_press
            && now.saturating_duration_since(prev) <= self.window
        {
            self.last_press = None;
            return true;
        }
        self.last_press = Some(now);
        false
    }

    /// True if a first Escape was pressed and the confirmation window is still open.
    pub fn armed_at(&self, now: Instant) -> bool {
        self.last_press
            .is_some_and(|prev| now.saturating_duration_since(prev) <= self.window)
    }

    pub fn reset(&mut self) {
        self.last_press = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogKind {
    Reply,
    Status,
    Warning,
    Error,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub kind: LogKind,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BarAction {
    Connect {
        prompt: Option<String>,
        mic: bool,
        overlay: bool,
        hyprland_bindings: bool,
    },
    SendText(String),
    Disconnect,
    EmergencyStop,
    TestOverlay {
        overlay: bool,
    },
    ClearOverlay,
    Shutdown,
}

/// Pure, UI-independent state machine for the floating control bar.
#[derive(Debug)]
pub struct BarState {
    pub base_opts: Options,
    pub connection: ConnectionState,
    pub prompt_draft: String,
    pub mic: bool,
    pub overlay: bool,
    pub hyprland_bindings: bool,
    pub status_line: String,
    pub status_tone: Tone,
    pub log_open: bool,
    pub logs: VecDeque<LogEntry>,
    pub double_escape: DoubleEscape,
}

impl BarState {
    pub fn new(opts: Options) -> Self {
        let mic = opts.mic;
        let overlay = !opts.no_overlay && opts.mode != Mode::Android;
        let hyprland_bindings = opts.share_hyprland_bindings();
        let prompt_draft = opts.prompt().to_owned();
        Self {
            base_opts: opts,
            connection: ConnectionState::Disconnected,
            prompt_draft,
            mic,
            overlay,
            hyprland_bindings,
            status_line: "Ready — enter a prompt or click Connect".into(),
            status_tone: Tone::Info,
            log_open: false,
            logs: VecDeque::new(),
            double_escape: DoubleEscape::new(),
        }
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.connection, ConnectionState::Disconnected)
    }

    pub fn push_log(&mut self, kind: LogKind, text: impl Into<String>) {
        self.logs.push_back(LogEntry {
            kind,
            text: text.into(),
        });
    }

    /// Build session `Options` reflecting the bar's current toggles and optional prompt.
    pub fn session_options(&self, prompt: Option<String>) -> Options {
        let mut opts = self.base_opts.clone();
        opts.mic = self.mic;
        opts.no_overlay = !self.overlay;
        opts.set_share_hyprland_bindings(self.hyprland_bindings);
        opts.set_prompt(prompt);
        opts
    }

    /// Handle submitting the prompt input box.
    /// Starts a session if disconnected, or sends mid-session text if already active.
    pub fn submit_prompt(&mut self) -> Option<BarAction> {
        let text = self.prompt_draft.trim().to_owned();
        if text.is_empty() {
            return None;
        }
        self.prompt_draft.clear();
        self.push_log(LogKind::User, format!("You: {text}"));
        if self.is_active() {
            Some(BarAction::SendText(text))
        } else {
            self.connection = ConnectionState::Connecting;
            self.status_line = "Connecting to Skydive…".into();
            self.status_tone = Tone::Info;
            Some(BarAction::Connect {
                prompt: Some(text),
                mic: self.mic,
                overlay: self.overlay,
                hyprland_bindings: self.hyprland_bindings,
            })
        }
    }

    pub fn connect_action(&mut self) -> Option<BarAction> {
        if self.is_active() {
            return None;
        }
        let draft = self.prompt_draft.trim().to_owned();
        let prompt = if draft.is_empty() {
            None
        } else {
            self.prompt_draft.clear();
            self.push_log(LogKind::User, format!("You: {draft}"));
            Some(draft)
        };
        self.connection = ConnectionState::Connecting;
        self.status_line = "Connecting to Skydive…".into();
        self.status_tone = Tone::Info;
        Some(BarAction::Connect {
            prompt,
            mic: self.mic,
            overlay: self.overlay,
            hyprland_bindings: self.hyprland_bindings,
        })
    }

    pub fn trigger_emergency_stop(&mut self, reason: &str) -> BarAction {
        self.double_escape.reset();
        self.connection = ConnectionState::Disconnected;
        self.status_line = reason.to_owned();
        self.status_tone = Tone::Warning;
        self.push_log(LogKind::Warning, reason);
        BarAction::EmergencyStop
    }

    pub fn handle_escape(&mut self, now: Instant) -> Option<BarAction> {
        if self.double_escape.record(now) {
            Some(self.trigger_emergency_stop(
                "Emergency stop (Esc Esc) — session stopped, input released, overlay cleared",
            ))
        } else {
            None
        }
    }

    pub fn apply_event(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::State(state) => {
                self.connection = state;
                match state {
                    ConnectionState::Connecting => {
                        self.status_line = "Connecting to Skydive…".into();
                        self.status_tone = Tone::Info;
                    }
                    ConnectionState::Connected => {
                        self.status_line = "Connected to Skydive".into();
                        self.status_tone = Tone::Info;
                    }
                    ConnectionState::Demo => {
                        self.status_line = "Overlay preview active".into();
                        self.status_tone = Tone::Info;
                    }
                    ConnectionState::Disconnected => {
                        if self.status_line == "Connecting to Skydive…"
                            || self.status_line == "Connected to Skydive"
                        {
                            self.status_line = "Disconnected".into();
                            self.status_tone = Tone::Info;
                        }
                    }
                }
            }
            SessionEvent::Status { text, tone } => {
                self.status_tone = tone;
                if text.trim().is_empty() {
                    if self.connection == ConnectionState::Connected {
                        self.status_line = "Connected to Skydive".into();
                    }
                } else {
                    self.status_line = text.clone();
                    let kind = match tone {
                        Tone::Info => LogKind::Status,
                        Tone::Warning => LogKind::Warning,
                        Tone::Error => LogKind::Error,
                    };
                    self.push_log(kind, text);
                }
            }
            SessionEvent::Reply(text) => {
                self.status_line = text.clone();
                self.status_tone = Tone::Info;
                self.push_log(LogKind::Reply, text);
            }
            SessionEvent::Log(line) => {
                let kind = if line.contains("error") || line.contains("failed") {
                    self.status_line = line.clone();
                    self.status_tone = Tone::Error;
                    LogKind::Error
                } else {
                    LogKind::Status
                };
                self.push_log(kind, line);
            }
            SessionEvent::Cleared => {
                self.push_log(LogKind::Status, "Overlay cleared");
                if self.connection == ConnectionState::Demo {
                    self.connection = ConnectionState::Disconnected;
                }
                self.status_line = "Overlay cleared".into();
                self.status_tone = Tone::Info;
            }
        }
    }
}

struct ActiveSession {
    control: mpsc::Sender<ControlCommand>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

struct PreviewOverlay {
    renderer: Renderer,
    screen: Screen,
}

async fn clear_preview(preview: &mut Option<PreviewOverlay>) {
    if let Some(p) = preview.as_ref() {
        let _ = p
            .renderer
            .apply(&json!({"type": "annotations.clear"}))
            .await;
        let _ = p.renderer.status("", Tone::Info).await;
    }
}

async fn drop_preview(preview: &mut Option<PreviewOverlay>) {
    if let Some(p) = preview.take() {
        let _ = p.renderer.reset().await;
    }
}

fn emit(
    tx: &mpsc::UnboundedSender<SessionEvent>,
    repaint: &Arc<Mutex<Option<egui::Context>>>,
    event: SessionEvent,
) {
    let _ = tx.send(event);
    if let Some(ctx) = repaint.lock().unwrap().as_ref() {
        ctx.request_repaint();
    }
}

async fn stop_active(active: &mut Option<ActiveSession>) {
    if let Some(session) = active.take() {
        session.cancel.cancel();
        let _ = session.control.try_send(ControlCommand::Disconnect);
        let _ = tokio::time::timeout(Duration::from_secs(4), session.task).await;
    }
}

fn spawn_driver(
    runtime: &Handle,
    base_opts: Options,
    trace: Trace,
    mut actions: mpsc::UnboundedReceiver<BarAction>,
    events: mpsc::UnboundedSender<SessionEvent>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
) -> tokio::task::JoinHandle<()> {
    runtime.spawn(async move {
        let mut active: Option<ActiveSession> = None;
        let mut preview: Option<PreviewOverlay> = None;

        while let Some(action) = actions.recv().await {
            if active.as_ref().is_some_and(|s| s.task.is_finished()) {
                active = None;
            }
            match action {
                BarAction::Connect {
                    prompt,
                    mic,
                    overlay,
                    hyprland_bindings,
                } => {
                    stop_active(&mut active).await;
                    drop_preview(&mut preview).await;

                    let mut session_opts = base_opts.clone();
                    session_opts.mic = mic;
                    session_opts.no_overlay = !overlay;
                    session_opts.set_share_hyprland_bindings(hyprland_bindings);
                    session_opts.set_prompt(prompt);

                    #[cfg(not(windows))]
                    if session_opts.mic && crate::options::executable("pacat").is_none() {
                        emit(
                            &events,
                            &repaint,
                            SessionEvent::Log(
                                "Microphone error: install pacat for microphone access".into(),
                            ),
                        );
                        emit(
                            &events,
                            &repaint,
                            SessionEvent::State(ConnectionState::Disconnected),
                        );
                        continue;
                    }

                    let (ctrl_tx, ctrl_rx) = mpsc::channel(32);
                    let cancel = CancellationToken::new();
                    let cancel_child = cancel.clone();
                    let trace_clone = trace.clone();
                    let events_clone = events.clone();
                    let repaint_clone = repaint.clone();

                    // Forward SessionEvents while waking the egui viewport immediately.
                    let (inner_tx, mut inner_rx) = mpsc::unbounded_channel();
                    let forward_events = events.clone();
                    let forward_repaint = repaint.clone();
                    tokio::spawn(async move {
                        while let Some(ev) = inner_rx.recv().await {
                            emit(&forward_events, &forward_repaint, ev);
                        }
                    });

                    let task = tokio::spawn(async move {
                        emit(
                            &events_clone,
                            &repaint_clone,
                            SessionEvent::State(ConnectionState::Connecting),
                        );
                        let backend = match Backend::open(&session_opts).await {
                            Ok(backend) => backend,
                            Err(e) => {
                                emit(
                                    &events_clone,
                                    &repaint_clone,
                                    SessionEvent::Log(format!("Backend error: {e:#}")),
                                );
                                emit(
                                    &events_clone,
                                    &repaint_clone,
                                    SessionEvent::State(ConnectionState::Disconnected),
                                );
                                return;
                            }
                        };
                        if let Err(e) = crate::native::run_controlled(
                            &session_opts,
                            backend,
                            trace_clone,
                            ctrl_rx,
                            inner_tx,
                            cancel_child,
                        )
                        .await
                        {
                            eprintln!("[BAR] Session ended with error: {e:#}");
                        }
                    });

                    active = Some(ActiveSession {
                        control: ctrl_tx,
                        cancel,
                        task,
                    });
                }
                BarAction::SendText(text) => {
                    if let Some(session) = &active
                        && session
                            .control
                            .send(ControlCommand::SubmitText(text))
                            .await
                            .is_err()
                    {
                        emit(
                            &events,
                            &repaint,
                            SessionEvent::Log("Session is no longer accepting input".into()),
                        );
                    }
                }
                BarAction::Disconnect => {
                    stop_active(&mut active).await;
                    emit(
                        &events,
                        &repaint,
                        SessionEvent::State(ConnectionState::Disconnected),
                    );
                }
                BarAction::EmergencyStop => {
                    stop_active(&mut active).await;
                    drop_preview(&mut preview).await;
                    emit(
                        &events,
                        &repaint,
                        SessionEvent::State(ConnectionState::Disconnected),
                    );
                }
                BarAction::TestOverlay { overlay } => {
                    if !overlay {
                        emit(
                            &events,
                            &repaint,
                            SessionEvent::Log("Enable Overlay toggle to test ink".into()),
                        );
                        continue;
                    }
                    if let Some(session) = &active {
                        let _ = session.control.send(ControlCommand::TestOverlay).await;
                        emit(
                            &events,
                            &repaint,
                            SessionEvent::Log("Drew test overlay on active session".into()),
                        );
                        continue;
                    }
                    if preview.is_none() {
                        match demo::open_preview_renderer(&base_opts).await {
                            Ok((renderer, screen, is_desktop_overlay)) => {
                                let label = if is_desktop_overlay {
                                    "Desktop overlay ready"
                                } else {
                                    "Sandbox overlay ready (no desktop overlay available)"
                                };
                                emit(&events, &repaint, SessionEvent::Log(label.into()));
                                preview = Some(PreviewOverlay { renderer, screen });
                            }
                            Err(e) => {
                                emit(
                                    &events,
                                    &repaint,
                                    SessionEvent::Log(format!("Overlay error: {e:#}")),
                                );
                                continue;
                            }
                        }
                    }
                    if let Some(p) = preview.as_ref() {
                        let _ = p
                            .renderer
                            .status("freefall Overlay Test — click right through", Tone::Info)
                            .await;
                        let mut ok = true;
                        for cmd in demo::sample_overlay_commands(p.screen) {
                            if let Err(e) = p.renderer.apply(&cmd).await {
                                emit(
                                    &events,
                                    &repaint,
                                    SessionEvent::Log(format!("Test overlay error: {e:#}")),
                                );
                                ok = false;
                                break;
                            }
                        }
                        if ok {
                            emit(
                                &events,
                                &repaint,
                                SessionEvent::State(ConnectionState::Demo),
                            );
                            emit(
                                &events,
                                &repaint,
                                SessionEvent::Log(
                                    "Rendered sample click-through ink overlay".into(),
                                ),
                            );
                        }
                    }
                }
                BarAction::ClearOverlay => {
                    if let Some(session) = &active {
                        let _ = session.control.send(ControlCommand::ClearOverlay).await;
                    }
                    clear_preview(&mut preview).await;
                    emit(&events, &repaint, SessionEvent::Cleared);
                }
                BarAction::Shutdown => {
                    stop_active(&mut active).await;
                    drop_preview(&mut preview).await;
                    break;
                }
            }
        }
        stop_active(&mut active).await;
        drop_preview(&mut preview).await;
    })
}

struct BarApp {
    state: BarState,
    palette: Palette,
    wordmark: egui::TextureHandle,
    actions: mpsc::UnboundedSender<BarAction>,
    events: mpsc::UnboundedReceiver<SessionEvent>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
    requested_height: f32,
}

impl BarApp {
    fn new(
        opts: Options,
        wordmark: egui::TextureHandle,
        actions: mpsc::UnboundedSender<BarAction>,
        events: mpsc::UnboundedReceiver<SessionEvent>,
        repaint: Arc<Mutex<Option<egui::Context>>>,
    ) -> Self {
        Self {
            palette: Palette::for_theme(opts.bar_theme),
            state: BarState::new(opts),
            wordmark,
            actions,
            events,
            repaint,
            requested_height: BAR_HEIGHT_INITIAL,
        }
    }

    fn dispatch(&self, action: BarAction) {
        let _ = self.actions.send(action);
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.state.apply_event(event);
        }
    }

    fn mode_badge(&self) -> &'static str {
        match self.state.base_opts.mode {
            Mode::Linux => "Linux",
            Mode::Windows => "Windows",
            Mode::Sandbox => "Sandbox",
            Mode::Android => "Android",
        }
    }

    fn connection_badge(&self) -> (&'static str, Color32) {
        let p = &self.palette;
        match self.state.connection {
            ConnectionState::Disconnected => ("Disconnected", p.muted),
            ConnectionState::Connecting => ("Connecting…", p.amber),
            ConnectionState::Connected => ("Connected", p.green),
            ConnectionState::Demo => ("Demo", p.accent),
        }
    }

    /// Keeps the window exactly as tall as its content. Equal size limits make
    /// tiling compositors float the bar.
    fn fit_height(&mut self, ctx: &egui::Context, content_height: f32) {
        let height = content_height.ceil();
        if (height - self.requested_height).abs() < 0.5 {
            return;
        }
        self.requested_height = height;
        let size = Vec2::new(BAR_WIDTH, height);
        ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(size));
        ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(size));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
    }
}

#[derive(Clone, Copy)]
struct Palette {
    dark: bool,
    panel: Color32,
    surface: Color32,
    input: Color32,
    border: Color32,
    text: Color32,
    muted: Color32,
    faint: Color32,
    primary: Color32,
    on_primary: Color32,
    accent: Color32,
    accent_bg: Color32,
    green: Color32,
    amber: Color32,
    warn_bg: Color32,
    red: Color32,
    red_text: Color32,
    danger_bg: Color32,
    log_bg: Color32,
}

impl Palette {
    const LIGHT: Self = Self {
        dark: false,
        panel: Color32::from_rgb(248, 250, 253),
        surface: Color32::from_rgb(234, 240, 248),
        input: Color32::WHITE,
        border: Color32::from_rgb(203, 214, 229),
        text: Color32::from_rgb(20, 31, 50),
        muted: Color32::from_rgb(88, 104, 130),
        faint: Color32::from_rgb(157, 170, 190),
        primary: Color32::from_rgb(14, 126, 235),
        on_primary: Color32::WHITE,
        accent: Color32::from_rgb(10, 108, 208),
        accent_bg: Color32::from_rgb(221, 237, 255),
        green: Color32::from_rgb(16, 146, 72),
        amber: Color32::from_rgb(178, 92, 0),
        warn_bg: Color32::from_rgb(255, 240, 212),
        red: Color32::from_rgb(217, 45, 45),
        red_text: Color32::from_rgb(186, 32, 32),
        danger_bg: Color32::from_rgb(253, 228, 228),
        log_bg: Color32::from_rgb(239, 244, 250),
    };

    const DARK: Self = Self {
        dark: true,
        panel: Color32::from_rgb(18, 22, 31),
        surface: Color32::from_rgb(30, 38, 53),
        input: Color32::from_rgb(12, 16, 24),
        border: Color32::from_rgb(52, 65, 87),
        text: Color32::from_rgb(236, 241, 249),
        muted: Color32::from_rgb(150, 164, 186),
        faint: Color32::from_rgb(92, 105, 127),
        primary: Color32::from_rgb(16, 138, 150),
        on_primary: Color32::WHITE,
        accent: Color32::from_rgb(64, 220, 240),
        accent_bg: Color32::from_rgb(16, 56, 62),
        green: Color32::from_rgb(51, 217, 115),
        amber: Color32::from_rgb(242, 163, 58),
        warn_bg: Color32::from_rgb(66, 36, 14),
        red: Color32::from_rgb(214, 58, 58),
        red_text: Color32::from_rgb(255, 140, 140),
        danger_bg: Color32::from_rgb(76, 24, 24),
        log_bg: Color32::from_rgb(12, 16, 24),
    };

    fn for_theme(theme: BarTheme) -> Self {
        match theme {
            BarTheme::Light => Self::LIGHT,
            BarTheme::Dark => Self::DARK,
        }
    }

    fn primary_tint(&self) -> Tint {
        Tint::solid(self.primary, self.on_primary)
    }

    fn danger_tint(&self) -> Tint {
        Tint::solid(self.red, Color32::WHITE)
    }

    fn danger_soft_tint(&self) -> Tint {
        Tint {
            fill: self.danger_bg,
            stroke: mix(self.danger_bg, self.red, 0.55),
            text: self.red_text,
        }
    }

    fn secondary_tint(&self) -> Tint {
        Tint {
            fill: self.surface,
            stroke: self.border,
            text: self.text,
        }
    }

    fn accent_tint(&self) -> Tint {
        Tint {
            fill: self.accent_bg,
            stroke: mix(self.accent_bg, self.accent, 0.45),
            text: self.accent,
        }
    }

    fn warning_tint(&self) -> Tint {
        Tint {
            fill: self.warn_bg,
            stroke: mix(self.warn_bg, self.amber, 0.55),
            text: self.amber,
        }
    }

    fn off_tint(&self) -> Tint {
        Tint {
            fill: self.surface,
            stroke: self.border,
            text: self.muted,
        }
    }

    fn ghost_tint(&self) -> Tint {
        Tint::solid(Color32::TRANSPARENT, self.muted)
    }

    fn disabled(&self, tint: Tint) -> Tint {
        if tint.fill == Color32::TRANSPARENT {
            return Tint::solid(Color32::TRANSPARENT, self.faint);
        }
        Tint {
            fill: mix(tint.fill, self.panel, 0.6),
            stroke: mix(tint.stroke, self.panel, 0.6),
            text: mix(tint.text, self.panel, 0.5),
        }
    }
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let lerp = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
}

#[derive(Clone, Copy)]
struct Tint {
    fill: Color32,
    stroke: Color32,
    text: Color32,
}

impl Tint {
    const fn solid(fill: Color32, text: Color32) -> Self {
        Self {
            fill,
            stroke: fill,
            text,
        }
    }

    fn pressed(self, amount: f32) -> Self {
        if self.fill == Color32::TRANSPARENT {
            return Self {
                fill: self.text.gamma_multiply(amount),
                ..self
            };
        }
        Self {
            fill: mix(self.fill, self.text, amount),
            stroke: mix(self.stroke, self.text, amount),
            text: self.text,
        }
    }
}

/// Shapes drawn instead of glyphs the bundled fonts lack.
#[derive(Clone, Copy)]
enum Lead {
    None,
    Dot { filled: bool },
    Chevron { open: bool },
}

#[derive(Clone, Copy)]
struct ButtonSpec {
    font: f32,
    height: f32,
    min_width: f32,
    pad: f32,
    radius: u8,
}

impl ButtonSpec {
    const ACTION: Self = Self {
        font: 12.5,
        height: 26.0,
        min_width: 0.0,
        pad: 12.0,
        radius: 8,
    };
    const SEND: Self = Self {
        font: 13.0,
        height: 32.0,
        min_width: 68.0,
        pad: 14.0,
        radius: 8,
    };
    const CHIP: Self = Self {
        font: 12.0,
        height: 24.0,
        min_width: 0.0,
        pad: 10.0,
        radius: 12,
    };
    const GHOST: Self = Self {
        font: 12.0,
        height: 22.0,
        min_width: 0.0,
        pad: 6.0,
        radius: 6,
    };
    const CLOSE: Self = Self {
        font: 17.0,
        height: 26.0,
        min_width: 26.0,
        pad: 6.0,
        radius: 8,
    };
}

const LEAD_SIZE: f32 = 7.0;
const LEAD_GAP: f32 = 6.0;

fn button(
    ui: &mut egui::Ui,
    label: &str,
    tint: Tint,
    lead: Lead,
    enabled: bool,
    spec: ButtonSpec,
) -> egui::Response {
    let font = FontId::proportional(spec.font);
    let text_width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), tint.text)
        .size()
        .x;
    let lead_width = match lead {
        Lead::None => 0.0,
        _ => LEAD_SIZE + LEAD_GAP,
    };
    let width = (text_width + lead_width + spec.pad * 2.0).max(spec.min_width);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, spec.height), sense);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));

    if ui.is_rect_visible(rect) {
        let tint = if response.is_pointer_button_down_on() {
            tint.pressed(0.2)
        } else if response.hovered() && enabled {
            tint.pressed(0.1)
        } else {
            tint
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            CornerRadius::same(spec.radius),
            tint.fill,
            Stroke::new(1.0, tint.stroke),
            StrokeKind::Inside,
        );
        let galley = painter.layout_no_wrap(label.to_owned(), font, tint.text);
        let content_width = galley.size().x + lead_width;
        let left = rect.center().x - content_width / 2.0;
        let center = Pos2::new(left + LEAD_SIZE / 2.0, rect.center().y);
        match lead {
            Lead::None => {}
            Lead::Dot { filled: true } => {
                painter.circle_filled(center, LEAD_SIZE / 2.0, tint.text);
            }
            Lead::Dot { filled: false } => {
                painter.circle_stroke(center, LEAD_SIZE / 2.0 - 0.75, Stroke::new(1.5, tint.text));
            }
            Lead::Chevron { open } => {
                let r = LEAD_SIZE / 2.0;
                let points = if open {
                    vec![
                        center + Vec2::new(-r, -r * 0.6),
                        center + Vec2::new(r, -r * 0.6),
                        center + Vec2::new(0.0, r * 0.8),
                    ]
                } else {
                    vec![
                        center + Vec2::new(-r * 0.6, -r),
                        center + Vec2::new(r * 0.8, 0.0),
                        center + Vec2::new(-r * 0.6, r),
                    ]
                };
                painter.add(egui::Shape::convex_polygon(points, tint.text, Stroke::NONE));
            }
        }
        painter.galley(
            Pos2::new(left + lead_width, rect.center().y - galley.size().y / 2.0),
            galley,
            tint.text,
        );
    }

    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn toggle_chip(
    ui: &mut egui::Ui,
    palette: &Palette,
    selected: &mut bool,
    label: &str,
    enabled: bool,
    warning: bool,
) -> egui::Response {
    let tint = match (*selected, warning) {
        (true, true) => palette.warning_tint(),
        (true, false) => palette.accent_tint(),
        (false, _) => palette.off_tint(),
    };
    let tint = if enabled {
        tint
    } else {
        palette.disabled(tint)
    };
    let response = button(
        ui,
        label,
        tint,
        Lead::Dot { filled: *selected },
        enabled,
        ButtonSpec::CHIP,
    );
    if response.clicked() {
        *selected = !*selected;
    }
    response
}

fn action_button(
    ui: &mut egui::Ui,
    palette: &Palette,
    label: &str,
    tint: Tint,
    enabled: bool,
    spec: ButtonSpec,
) -> egui::Response {
    let tint = if enabled {
        tint
    } else {
        palette.disabled(palette.secondary_tint())
    };
    button(ui, label, tint, Lead::None, enabled, spec)
}

fn status_pill(ui: &mut egui::Ui, palette: &Palette, label: &str, color: Color32) {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), FontId::proportional(11.5), color);
    let size = Vec2::new(galley.size().x + LEAD_SIZE + LEAD_GAP + 18.0, 22.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(11),
        mix(palette.panel, color, 0.1),
        Stroke::new(1.0, mix(palette.panel, color, 0.4)),
        StrokeKind::Inside,
    );
    let left = rect.left() + 9.0;
    painter.circle_filled(
        Pos2::new(left + LEAD_SIZE / 2.0, rect.center().y),
        LEAD_SIZE / 2.0,
        color,
    );
    painter.galley(
        Pos2::new(
            left + LEAD_SIZE + LEAD_GAP,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        color,
    );
}

fn configure_visuals(ctx: &egui::Context, p: &Palette) {
    let mut visuals = if p.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.disabled_alpha = 1.0;
    visuals.window_fill = p.panel;
    visuals.window_stroke = Stroke::new(1.0, p.border);
    visuals.panel_fill = p.panel;
    visuals.extreme_bg_color = p.input;
    visuals.faint_bg_color = p.surface;
    visuals.widgets.noninteractive.bg_fill = p.surface;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    for widget in [
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
    ] {
        widget.bg_fill = p.surface;
        widget.weak_bg_fill = p.surface;
        widget.bg_stroke = Stroke::new(1.0, p.border);
        widget.fg_stroke = Stroke::new(1.0, p.text);
        widget.corner_radius = CornerRadius::same(8);
    }
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, mix(p.border, p.accent, 0.5));
    visuals.selection.bg_fill = mix(p.input, p.primary, 0.3);
    visuals.selection.stroke = Stroke::new(1.5, p.primary);
    ctx.set_visuals(visuals);
}

impl eframe::App for BarApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        egui::Rgba::from(self.palette.panel).to_array()
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        {
            let mut slot = self.repaint.lock().unwrap();
            if slot.is_none() {
                *slot = Some(ctx.clone());
            }
        }
        self.drain_events();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let p = self.palette;
        self.drain_events();

        let now = Instant::now();
        if ctx.input(|i| i.key_pressed(Key::Escape))
            && let Some(action) = self.state.handle_escape(now)
        {
            self.dispatch(action);
        }
        if self.state.double_escape.armed_at(now) {
            ctx.request_repaint_after(Duration::from_millis(120));
        }

        // Square and opaque: the compositor owns rounding, borders and shadows.
        let panel_frame = Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0, p.border))
            .inner_margin(Margin::symmetric(16, 12));
        let chrome_height = panel_frame.total_margin().sum().y;

        let content_height = egui::CentralPanel::default()
            .frame(panel_frame)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);

                let drag_handle = ui.interact(
                    egui::Rect::from_min_size(
                        ui.cursor().min,
                        Vec2::new(ui.available_width(), ButtonSpec::ACTION.height),
                    ),
                    ui.scope_id().with("drag_handle"),
                    Sense::drag(),
                );
                if drag_handle.drag_started() {
                    ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                }

                ui.horizontal(|ui| {
                    ui.set_min_height(ButtonSpec::ACTION.height);
                    ui.add(
                        egui::Image::new(&self.wordmark)
                            .max_height(25.0)
                            .alt_text("Freefall"),
                    );
                    ui.label(RichText::new(self.mode_badge()).size(11.5).color(p.muted));
                    let (badge_text, badge_color) = self.connection_badge();
                    status_pill(ui, &p, badge_text, badge_color);

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let close =
                            button(ui, "×", p.ghost_tint(), Lead::None, true, ButtonSpec::CLOSE);
                        if close.on_hover_text("Close control bar").clicked() {
                            self.dispatch(BarAction::Shutdown);
                            ctx.send_viewport_cmd(ViewportCommand::Close);
                        }

                        let stop = action_button(
                            ui,
                            &p,
                            "Stop",
                            p.danger_tint(),
                            self.state.is_active(),
                            ButtonSpec::ACTION,
                        );
                        if stop
                            .on_hover_text("Emergency stop (or press Esc twice)")
                            .clicked()
                        {
                            let action = self.state.trigger_emergency_stop(
                                "Stopped — input released and overlay cleared",
                            );
                            self.dispatch(action);
                        }

                        if matches!(
                            self.state.connection,
                            ConnectionState::Connected | ConnectionState::Connecting
                        ) {
                            let disconnect = action_button(
                                ui,
                                &p,
                                "Disconnect",
                                p.danger_soft_tint(),
                                true,
                                ButtonSpec::ACTION,
                            );
                            if disconnect.clicked() {
                                self.dispatch(BarAction::Disconnect);
                            }
                        } else {
                            let connect = action_button(
                                ui,
                                &p,
                                "Connect",
                                p.primary_tint(),
                                true,
                                ButtonSpec::ACTION,
                            );
                            if connect.clicked()
                                && let Some(action) = self.state.connect_action()
                            {
                                self.dispatch(action);
                            }
                        }
                    });
                });

                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let can_send = !self.state.prompt_draft.trim().is_empty();
                        let send = action_button(
                            ui,
                            &p,
                            "Send",
                            p.primary_tint(),
                            can_send,
                            ButtonSpec::SEND,
                        );
                        let input = ui.add_sized(
                            Vec2::new(ui.available_width(), ButtonSpec::SEND.height),
                            TextEdit::singleline(&mut self.state.prompt_draft)
                                .font(FontId::proportional(14.0))
                                .hint_text(
                                    RichText::new("Ask Skydive… (Enter to connect or send)")
                                        .color(p.faint),
                                )
                                .margin(Margin::symmetric(10, 7)),
                        );
                        let enter_pressed =
                            input.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        if (enter_pressed || send.clicked())
                            && let Some(action) = self.state.submit_prompt()
                        {
                            self.dispatch(action);
                            input.request_focus();
                        }
                    });
                });

                let session_running = matches!(
                    self.state.connection,
                    ConnectionState::Connected | ConnectionState::Connecting
                );
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    toggle_chip(ui, &p, &mut self.state.mic, "Mic", !session_running, false)
                        .on_hover_text("Stream microphone (applies on next Connect)");

                    let overlay_supported = self.state.base_opts.mode != Mode::Android;
                    let actions = self.state.base_opts.has_local_actions() && self.state.overlay;
                    toggle_chip(
                        ui,
                        &p,
                        &mut self.state.overlay,
                        if actions { "Overlay + @ff" } else { "Overlay" },
                        !session_running && overlay_supported,
                        false,
                    )
                    .on_hover_text(if actions {
                        "Click-through desktop ink overlay and configured @ff actions"
                    } else {
                        "Click-through desktop ink overlay"
                    });

                    if self.state.base_opts.mode == Mode::Linux
                        && crate::backend::capture::current_compositor()
                            == crate::backend::capture::Compositor::Hyprland
                    {
                        toggle_chip(
                            ui,
                            &p,
                            &mut self.state.hyprland_bindings,
                            "Shortcuts",
                            !session_running,
                            false,
                        )
                        .on_hover_text(
                            "Share described Hyprland Super shortcuts in session context (applies on next Connect)",
                        );
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let clear = action_button(
                            ui,
                            &p,
                            "Clear overlay",
                            p.secondary_tint(),
                            true,
                            ButtonSpec::CHIP,
                        );
                        if clear.clicked() {
                            self.dispatch(BarAction::ClearOverlay);
                        }

                        let test = action_button(
                            ui,
                            &p,
                            "Test overlay",
                            p.accent_tint(),
                            self.state.overlay,
                            ButtonSpec::CHIP,
                        );
                        if test
                            .on_hover_text("Draw a local sample click-through ink box & label")
                            .clicked()
                        {
                            self.dispatch(BarAction::TestOverlay {
                                overlay: self.state.overlay,
                            });
                        }
                    });
                });

                let (line, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter().rect_filled(line, 0.0, p.border);

                ui.horizontal(|ui| {
                    let count = self.state.logs.len();
                    let drawer = button(
                        ui,
                        &format!("Log ({count})"),
                        p.ghost_tint(),
                        Lead::Chevron {
                            open: self.state.log_open,
                        },
                        true,
                        ButtonSpec::GHOST,
                    );
                    if drawer.clicked() {
                        self.state.log_open = !self.state.log_open;
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new("Esc Esc stops").size(11.0).color(p.faint));
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let status_color = match self.state.status_tone {
                                Tone::Info => p.muted,
                                Tone::Warning => p.amber,
                                Tone::Error => p.red_text,
                            };
                            let status_text = if self.state.double_escape.armed_at(now) {
                                RichText::new("Press Esc again for emergency stop!")
                                    .size(12.0)
                                    .color(p.amber)
                            } else {
                                RichText::new(&self.state.status_line)
                                    .size(12.0)
                                    .color(status_color)
                            };
                            ui.add(egui::Label::new(status_text).truncate());
                        });
                    });
                });

                if self.state.log_open {
                    Frame::new()
                        .fill(p.log_bg)
                        .stroke(Stroke::new(1.0, p.border))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            ScrollArea::vertical()
                                .max_height(LOG_HEIGHT)
                                .auto_shrink([false, false])
                                .stick_to_bottom(true)
                                .show(ui, |ui| {
                                    if self.state.logs.is_empty() {
                                        ui.label(
                                            RichText::new("No Skydive replies or events yet.")
                                                .size(12.0)
                                                .color(p.muted),
                                        );
                                    }
                                    for entry in &self.state.logs {
                                        let color = match entry.kind {
                                            LogKind::Reply => p.accent,
                                            LogKind::User => p.text,
                                            LogKind::Status => p.muted,
                                            LogKind::Warning => p.amber,
                                            LogKind::Error => p.red_text,
                                        };
                                        ui.label(
                                            RichText::new(&entry.text).size(12.0).color(color),
                                        );
                                    }
                                });
                        });
                }

                ui.min_rect().height()
            })
            .inner;

        self.fit_height(&ctx, content_height + chrome_height);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.dispatch(BarAction::Shutdown);
    }
}

fn load_wordmark(theme: BarTheme) -> Result<egui::ColorImage> {
    let png = match theme {
        BarTheme::Light => brand::WORDMARK,
        BarTheme::Dark => brand::WORDMARK_DARK,
    };
    let image = image::load_from_memory(png)?.into_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [image.width() as usize, image.height() as usize],
        &image,
    ))
}

pub fn run(opts: Options, runtime: Handle) -> Result<()> {
    let icon = eframe::icon_data::from_png_bytes(brand::ICON)?;
    let wordmark = load_wordmark(opts.bar_theme)?;
    let trace = Trace::open(opts.trace.as_deref())?;
    let (action_tx, action_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let repaint: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));

    let driver = spawn_driver(
        &runtime,
        opts.clone(),
        trace,
        action_rx,
        event_tx,
        repaint.clone(),
    );

    let initial_size = [BAR_WIDTH, BAR_HEIGHT_INITIAL];
    let native_options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("freefall")
            .with_app_id("freefall-bar")
            .with_icon(icon)
            .with_inner_size(initial_size)
            .with_min_inner_size(initial_size)
            .with_max_inner_size(initial_size)
            .with_decorations(false)
            .with_resizable(false)
            .with_always_on_top(),
        ..Default::default()
    };

    let palette = Palette::for_theme(opts.bar_theme);
    let shutdown_tx = action_tx.clone();
    let ui_result = eframe::run_native(
        "freefall",
        native_options,
        Box::new(move |cc| {
            configure_visuals(&cc.egui_ctx, &palette);
            let wordmark = cc.egui_ctx.load_texture(
                "freefall-wordmark",
                wordmark,
                egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear)),
            );
            Ok(Box::new(BarApp::new(
                opts, wordmark, action_tx, event_rx, repaint,
            )))
        }),
    );

    let _ = shutdown_tx.send(BarAction::Shutdown);
    runtime.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(5), driver).await;
    });

    ui_result.map_err(|e| anyhow::anyhow!("Native control bar failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn wordmark_background_blends_into_both_panels() -> Result<()> {
        for theme in [BarTheme::Light, BarTheme::Dark] {
            let logo = load_wordmark(theme)?;
            assert_eq!(logo[(0, 0)], Color32::TRANSPARENT);
            assert!(logo.pixels().iter().any(|p| p.a() == 255));
            assert!(
                logo.pixels()
                    .iter()
                    .all(|p| p.a() != 0 || *p == Color32::TRANSPARENT)
            );
        }
        Ok(())
    }

    #[test]
    fn double_escape_triggers_within_window_and_resets() {
        let mut detector = DoubleEscape::with_window(Duration::from_millis(800));
        let t0 = Instant::now();

        assert!(!detector.record(t0));
        assert!(detector.armed_at(t0 + Duration::from_millis(200)));
        assert!(!detector.armed_at(t0 + Duration::from_millis(900)));

        // Press after window expires re-arms instead of firing.
        assert!(!detector.record(t0 + Duration::from_millis(850)));
        // Second press within window fires and resets.
        assert!(detector.record(t0 + Duration::from_millis(1200)));
        assert!(!detector.armed_at(t0 + Duration::from_millis(1201)));
        // Immediate third press does not re-trigger without another pair.
        assert!(!detector.record(t0 + Duration::from_millis(1300)));
    }

    #[test]
    fn bar_state_defaults_and_session_options_respect_toggles() {
        let opts = Options::parse_from(["freefall", "--bar", "--mode", "linux"]);
        let mut state = BarState::new(opts);

        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert!(!state.mic);
        assert!(state.overlay);
        assert!(state.hyprland_bindings);

        state.mic = true;
        state.overlay = false;
        state.hyprland_bindings = false;
        let session_opts = state.session_options(Some("Open calculator".into()));
        assert!(session_opts.mic);
        assert!(session_opts.no_overlay);
        assert!(!session_opts.share_hyprland_bindings());
        assert_eq!(session_opts.prompt(), "Open calculator");
    }

    #[test]
    fn submit_prompt_connects_when_disconnected_and_sends_when_connected() {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let mut state = BarState::new(opts);

        // Blank prompt does nothing.
        state.prompt_draft = "   ".into();
        assert_eq!(state.submit_prompt(), None);

        // Submitting while disconnected initiates a new session with that prompt.
        state.prompt_draft = "Point at the green button".into();
        assert_eq!(
            state.submit_prompt(),
            Some(BarAction::Connect {
                prompt: Some("Point at the green button".into()),
                mic: false,
                overlay: true,
                hyprland_bindings: true,
            })
        );
        assert!(state.prompt_draft.is_empty());
        assert_eq!(state.connection, ConnectionState::Connecting);

        // Submitting once connected sends mid-session text.
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        state.prompt_draft = "Now circle the blue button".into();
        assert_eq!(
            state.submit_prompt(),
            Some(BarAction::SendText("Now circle the blue button".into()))
        );
        assert!(state.prompt_draft.is_empty());
    }

    #[test]
    fn double_escape_triggers_emergency_stop_action() {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let mut state = BarState::new(opts);
        state.apply_event(SessionEvent::State(ConnectionState::Connected));

        let t0 = Instant::now();
        assert_eq!(state.handle_escape(t0), None);
        assert_eq!(state.connection, ConnectionState::Connected);

        let action = state.handle_escape(t0 + Duration::from_millis(300));
        assert_eq!(action, Some(BarAction::EmergencyStop));
        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert!(state.status_line.contains("Emergency stop"));
    }

    #[test]
    fn bar_state_applies_session_events_and_keeps_full_log() {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let mut state = BarState::new(opts);

        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        assert_eq!(state.connection, ConnectionState::Connected);

        state.apply_event(SessionEvent::Reply("Click the settings gear.".into()));
        assert_eq!(state.status_line, "Click the settings gear.");
        assert_eq!(state.logs.back().unwrap().kind, LogKind::Reply);

        state.apply_event(SessionEvent::Status {
            text: "Safety check…".into(),
            tone: Tone::Warning,
        });
        assert_eq!(state.logs.back().unwrap().kind, LogKind::Warning);

        state.apply_event(SessionEvent::Cleared);
        assert_eq!(state.status_line, "Overlay cleared");

        for i in 0..120 {
            state.push_log(LogKind::Status, format!("entry-{i}"));
        }
        state.push_log(LogKind::Status, "entry-119");

        assert_eq!(state.logs.len(), 124);
        assert_eq!(state.logs.front().unwrap().text, "Click the settings gear.");
        assert_eq!(state.logs[122].text, "entry-119");
        assert_eq!(state.logs[123].text, "entry-119");
    }
}
