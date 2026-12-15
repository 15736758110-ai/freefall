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
    self, Align, Color32, CornerRadius, Frame, Key, Layout, Margin, RichText, ScrollArea, Sense,
    Stroke, TextEdit, Vec2, ViewportBuilder, ViewportCommand,
};
use serde_json::json;
use tokio::{runtime::Handle, sync::mpsc};
use tokio_util::sync::CancellationToken;

use crate::{
    backend::Backend,
    demo,
    ink::Tone,
    options::{Mode, Options, executable},
    protocol::{Screen, Trace},
    renderer::Renderer,
    session::{ConnectionState, ControlCommand, SessionEvent},
};

pub const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(800);
const BAR_WIDTH: f32 = 520.0;
const BAR_HEIGHT_COLLAPSED: f32 = 178.0;
const BAR_HEIGHT_EXPANDED: f32 = 324.0;
const MAX_LOG_ENTRIES: usize = 80;

const BG_PANEL: Color32 = Color32::from_rgb(18, 22, 31);
const BG_SURFACE: Color32 = Color32::from_rgb(26, 33, 46);
const BG_INPUT: Color32 = Color32::from_rgb(22, 28, 40);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(46, 58, 78);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(236, 241, 249);
const TEXT_MUTED: Color32 = Color32::from_rgb(142, 156, 178);
const ACCENT_CYAN: Color32 = Color32::from_rgb(38, 224, 242);
const ACCENT_TEAL: Color32 = Color32::from_rgb(19, 116, 96);
const ACCENT_GREEN: Color32 = Color32::from_rgb(51, 217, 115);
const ACCENT_AMBER: Color32 = Color32::from_rgb(242, 153, 38);
const ACCENT_RED: Color32 = Color32::from_rgb(214, 58, 58);
const BG_WARN: Color32 = Color32::from_rgb(66, 36, 14);
const BG_DANGER: Color32 = Color32::from_rgb(76, 24, 24);
const BG_LOG: Color32 = Color32::from_rgb(12, 16, 24);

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
        live_input: bool,
        overlay: bool,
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
    pub live_input: bool,
    pub overlay: bool,
    pub status_line: String,
    pub status_tone: Tone,
    pub log_open: bool,
    pub logs: VecDeque<LogEntry>,
    pub double_escape: DoubleEscape,
}

impl BarState {
    pub fn new(opts: Options) -> Self {
        let mic = opts.mic;
        let live_input = opts.live_input;
        let overlay = !opts.no_overlay && opts.mode != Mode::Android;
        let prompt_draft = opts.prompt().to_owned();
        Self {
            base_opts: opts,
            connection: ConnectionState::Disconnected,
            prompt_draft,
            mic,
            live_input,
            overlay,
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
        let text = text.into();
        if text.trim().is_empty() {
            return;
        }
        if self
            .logs
            .back()
            .is_some_and(|last| last.kind == kind && last.text == text)
        {
            return;
        }
        if self.logs.len() >= MAX_LOG_ENTRIES {
            self.logs.pop_front();
        }
        self.logs.push_back(LogEntry { kind, text });
    }

    /// Build session `Options` reflecting the bar's current toggles and optional prompt.
    pub fn session_options(&self, prompt: Option<String>) -> Options {
        let mut opts = self.base_opts.clone();
        opts.mic = self.mic;
        opts.live_input = self.live_input;
        opts.no_overlay = !self.overlay;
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
                live_input: self.live_input,
                overlay: self.overlay,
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
            live_input: self.live_input,
            overlay: self.overlay,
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
                    live_input,
                    overlay,
                } => {
                    stop_active(&mut active).await;
                    drop_preview(&mut preview).await;

                    let mut session_opts = base_opts.clone();
                    session_opts.mic = mic;
                    session_opts.live_input = live_input;
                    session_opts.no_overlay = !overlay;
                    session_opts.set_prompt(prompt);

                    if session_opts.mic && executable("pacat").is_none() {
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
                            Ok((renderer, screen, is_wayland)) => {
                                let label = if is_wayland {
                                    "Wayland overlay ready"
                                } else {
                                    "Sandbox overlay ready (no Wayland layer-shell)"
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
    actions: mpsc::UnboundedSender<BarAction>,
    events: mpsc::UnboundedReceiver<SessionEvent>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
    last_drawer_open: bool,
}

impl BarApp {
    fn new(
        opts: Options,
        actions: mpsc::UnboundedSender<BarAction>,
        events: mpsc::UnboundedReceiver<SessionEvent>,
        repaint: Arc<Mutex<Option<egui::Context>>>,
    ) -> Self {
        Self {
            state: BarState::new(opts),
            actions,
            events,
            repaint,
            last_drawer_open: false,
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
            Mode::Sandbox => "Sandbox",
            Mode::Android => "Android",
        }
    }

    fn connection_badge(&self) -> (&'static str, Color32) {
        match self.state.connection {
            ConnectionState::Disconnected => ("Disconnected", TEXT_MUTED),
            ConnectionState::Connecting => ("Connecting…", ACCENT_AMBER),
            ConnectionState::Connected => ("Connected", ACCENT_GREEN),
            ConnectionState::Demo => ("Demo", ACCENT_CYAN),
        }
    }
}

fn configure_visuals(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_PANEL;
    visuals.panel_fill = BG_PANEL;
    visuals.extreme_bg_color = BG_INPUT;
    visuals.faint_bg_color = BG_SURFACE;
    visuals.window_corner_radius = CornerRadius::same(14);
    visuals.widgets.noninteractive.bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_fill = BG_SURFACE;
    visuals.widgets.inactive.weak_bg_fill = BG_SURFACE;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(7);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(38, 48, 66);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(7);
    visuals.widgets.active.bg_fill = Color32::from_rgb(30, 58, 72);
    visuals.widgets.active.corner_radius = CornerRadius::same(7);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(38, 224, 242, 60);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_CYAN);
    ctx.set_visuals(visuals);
}

fn toggle_chip(
    ui: &mut egui::Ui,
    selected: &mut bool,
    label: &str,
    enabled: bool,
    warning: bool,
) -> egui::Response {
    let (fill, border, text_color) = if *selected && warning {
        (BG_WARN, ACCENT_AMBER, ACCENT_AMBER)
    } else if *selected {
        (Color32::from_rgb(16, 56, 62), ACCENT_CYAN, ACCENT_CYAN)
    } else {
        (BG_SURFACE, BORDER_SUBTLE, TEXT_MUTED)
    };
    let button = egui::Button::new(RichText::new(label).size(12.0).color(text_color).strong())
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(12));
    let response = ui.add_enabled(enabled, button);
    if response.clicked() {
        *selected = !*selected;
    }
    response
}

impl eframe::App for BarApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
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

        if self.state.log_open != self.last_drawer_open {
            self.last_drawer_open = self.state.log_open;
            let height = if self.state.log_open {
                BAR_HEIGHT_EXPANDED
            } else {
                BAR_HEIGHT_COLLAPSED
            };
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(BAR_WIDTH, height)));
        }

        let panel_frame = Frame::new()
            .fill(BG_PANEL)
            .stroke(Stroke::new(1.25, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::symmetric(14, 10));

        egui::CentralPanel::default()
            .frame(panel_frame)
            .show(ui, |ui| {
                // Top bar: title + mode + live badge + Connect/Disconnect + Stop + close.
                let header = ui.horizontal(|ui| {
                    let drag_handle = ui.interact(
                        egui::Rect::from_min_size(ui.cursor().min, Vec2::new(235.0, 24.0)),
                        ui.scope_id().with("drag_handle"),
                        Sense::drag(),
                    );
                    if drag_handle.drag_started() {
                        ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                    }

                    ui.label(
                        RichText::new("freefall")
                            .size(16.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new(self.mode_badge())
                            .size(11.5)
                            .color(TEXT_MUTED),
                    );

                    let (badge_text, badge_color) = self.connection_badge();
                    Frame::new()
                        .fill(BG_SURFACE)
                        .stroke(Stroke::new(1.0, badge_color.gamma_multiply(0.65)))
                        .corner_radius(CornerRadius::same(99))
                        .inner_margin(Margin::symmetric(8, 2))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!("● {badge_text}"))
                                    .size(11.5)
                                    .strong()
                                    .color(badge_color),
                            );
                        });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let close_btn = ui.add(
                            egui::Button::new(RichText::new("×").size(14.0).color(TEXT_MUTED))
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::NONE),
                        );
                        if close_btn.on_hover_text("Close control bar").clicked() {
                            self.dispatch(BarAction::Shutdown);
                            ctx.send_viewport_cmd(ViewportCommand::Close);
                        }

                        let stop_enabled = self.state.is_active();
                        let stop_btn = ui.add_enabled(
                            stop_enabled,
                            egui::Button::new(
                                RichText::new("Stop")
                                    .size(12.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(if stop_enabled { ACCENT_RED } else { BG_DANGER })
                            .corner_radius(CornerRadius::same(7)),
                        );
                        if stop_btn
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
                            let disconnect = ui.add(
                                egui::Button::new(
                                    RichText::new("Disconnect")
                                        .size(12.0)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                )
                                .fill(BG_DANGER)
                                .stroke(Stroke::new(1.0, ACCENT_RED))
                                .corner_radius(CornerRadius::same(7)),
                            );
                            if disconnect.clicked() {
                                self.dispatch(BarAction::Disconnect);
                            }
                        } else {
                            let connect = ui.add(
                                egui::Button::new(
                                    RichText::new("Connect")
                                        .size(12.0)
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(ACCENT_TEAL)
                                .corner_radius(CornerRadius::same(7)),
                            );
                            if connect.clicked()
                                && let Some(action) = self.state.connect_action()
                            {
                                self.dispatch(action);
                            }
                        }
                    });
                });
                let _ = header;

                ui.add_space(8.0);

                // Input row: single-line prompt box + Send button.
                ui.horizontal(|ui| {
                    let send_w = 64.0;
                    let input_w = (ui.available_width() - send_w - 8.0).max(120.0);
                    let response = ui.add_sized(
                        Vec2::new(input_w, 30.0),
                        TextEdit::singleline(&mut self.state.prompt_draft)
                            .hint_text(
                                RichText::new("Ask Skydive… (Enter to connect or send)")
                                    .color(TEXT_MUTED),
                            )
                            .margin(Margin::symmetric(10, 6)),
                    );
                    let enter_pressed =
                        response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));

                    let can_send = !self.state.prompt_draft.trim().is_empty();
                    let send_btn = ui.add_enabled(
                        can_send,
                        egui::Button::new(
                            RichText::new("Send")
                                .size(12.5)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .min_size(Vec2::new(send_w, 30.0))
                        .fill(ACCENT_TEAL)
                        .corner_radius(CornerRadius::same(7)),
                    );
                    if (enter_pressed || send_btn.clicked())
                        && let Some(action) = self.state.submit_prompt()
                    {
                        self.dispatch(action);
                        response.request_focus();
                    }
                });

                ui.add_space(8.0);

                // Controls row: Mic, Live Input, Overlay, Test Overlay, Clear Overlay.
                let session_running = matches!(
                    self.state.connection,
                    ConnectionState::Connected | ConnectionState::Connecting
                );
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;

                    let mic_label = if self.state.mic { "Mic ON" } else { "Mic" };
                    toggle_chip(ui, &mut self.state.mic, mic_label, !session_running, false)
                        .on_hover_text("Stream PulseAudio microphone (applies on next Connect)");

                    let live_label = if self.state.live_input {
                        "⚠ Live Input ON"
                    } else {
                        "Live Input"
                    };
                    toggle_chip(
                        ui,
                        &mut self.state.live_input,
                        live_label,
                        !session_running,
                        true,
                    )
                    .on_hover_text(
                        "OFF by default (dry-run). Enable to allow real keyboard/mouse input.",
                    );

                    let overlay_label = if self.state.overlay {
                        "Overlay ON"
                    } else {
                        "Overlay OFF"
                    };
                    let overlay_supported = self.state.base_opts.mode != Mode::Android;
                    toggle_chip(
                        ui,
                        &mut self.state.overlay,
                        overlay_label,
                        !session_running && overlay_supported,
                        false,
                    )
                    .on_hover_text("Click-through Wayland ink overlay");

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let clear_btn = ui.add(
                            egui::Button::new(
                                RichText::new("Clear Overlay")
                                    .size(11.5)
                                    .color(TEXT_PRIMARY),
                            )
                            .fill(BG_SURFACE)
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(7)),
                        );
                        if clear_btn.clicked() {
                            self.dispatch(BarAction::ClearOverlay);
                        }

                        let test_btn = ui.add_enabled(
                            self.state.overlay,
                            egui::Button::new(
                                RichText::new("Test Overlay").size(11.5).color(ACCENT_CYAN),
                            )
                            .fill(BG_SURFACE)
                            .stroke(Stroke::new(1.0, ACCENT_CYAN.gamma_multiply(0.55)))
                            .corner_radius(CornerRadius::same(7)),
                        );
                        if test_btn
                            .on_hover_text("Draw a local sample click-through ink box & label")
                            .clicked()
                        {
                            self.dispatch(BarAction::TestOverlay {
                                overlay: self.state.overlay,
                            });
                        }
                    });
                });

                ui.add_space(7.0);
                ui.separator();
                ui.add_space(4.0);

                // Compact status / collapsible reply log row.
                ui.horizontal(|ui| {
                    let arrow = if self.state.log_open { "▾" } else { "▸" };
                    let count = self.state.logs.len();
                    let drawer_btn = ui.add(
                        egui::Button::new(
                            RichText::new(format!("{arrow} Log ({count})"))
                                .size(11.5)
                                .color(TEXT_MUTED),
                        )
                        .fill(Color32::TRANSPARENT)
                        .stroke(Stroke::NONE),
                    );
                    if drawer_btn.clicked() {
                        self.state.log_open = !self.state.log_open;
                    }

                    let status_color = match self.state.status_tone {
                        Tone::Info => TEXT_MUTED,
                        Tone::Warning => ACCENT_AMBER,
                        Tone::Error => ACCENT_RED,
                    };
                    let status_text = if self.state.double_escape.armed_at(now) {
                        RichText::new("Press Esc again for emergency stop!")
                            .size(11.5)
                            .strong()
                            .color(ACCENT_AMBER)
                    } else {
                        RichText::new(&self.state.status_line)
                            .size(11.5)
                            .color(status_color)
                    };
                    ui.add(egui::Label::new(status_text).truncate());

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new("Esc×2 Stop")
                                .size(10.5)
                                .color(TEXT_MUTED.gamma_multiply(0.8)),
                        );
                    });
                });

                if self.state.log_open {
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(BG_LOG)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ScrollArea::vertical()
                                .max_height(122.0)
                                .stick_to_bottom(true)
                                .show(ui, |ui| {
                                    if self.state.logs.is_empty() {
                                        ui.label(
                                            RichText::new("No Skydive replies or events yet.")
                                                .size(12.0)
                                                .color(TEXT_MUTED),
                                        );
                                    } else {
                                        for entry in &self.state.logs {
                                            let color = match entry.kind {
                                                LogKind::Reply => ACCENT_CYAN,
                                                LogKind::User => TEXT_PRIMARY,
                                                LogKind::Status => TEXT_MUTED,
                                                LogKind::Warning => ACCENT_AMBER,
                                                LogKind::Error => ACCENT_RED,
                                            };
                                            ui.label(
                                                RichText::new(&entry.text).size(12.0).color(color),
                                            );
                                        }
                                    }
                                });
                        });
                }
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.dispatch(BarAction::Shutdown);
    }
}

pub fn run(opts: Options, runtime: Handle) -> Result<()> {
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

    let native_options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("freefall")
            .with_app_id("freefall-bar")
            .with_inner_size([BAR_WIDTH, BAR_HEIGHT_COLLAPSED])
            .with_min_inner_size([460.0, 156.0])
            .with_decorations(false)
            .with_transparent(true)
            .with_resizable(true)
            .with_always_on_top(),
        ..Default::default()
    };

    let shutdown_tx = action_tx.clone();
    let ui_result = eframe::run_native(
        "freefall",
        native_options,
        Box::new(move |cc| {
            configure_visuals(&cc.egui_ctx);
            Ok(Box::new(BarApp::new(opts, action_tx, event_rx, repaint)))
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
        assert!(!state.live_input, "Live Input must default to OFF");
        assert!(!state.mic);
        assert!(state.overlay);

        state.mic = true;
        state.live_input = true;
        state.overlay = false;
        let session_opts = state.session_options(Some("Open calculator".into()));
        assert!(session_opts.mic);
        assert!(session_opts.live_input);
        assert!(session_opts.no_overlay);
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
                live_input: false,
                overlay: true,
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
    fn bar_state_applies_session_events_and_caps_log() {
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
        assert_eq!(state.logs.len(), MAX_LOG_ENTRIES);
    }
}
